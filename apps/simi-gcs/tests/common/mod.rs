//! The real binary on a temporary root, and raw HTTP/1.1 to it.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct Server {
    pub child: Child,
    pub port: u16,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn start(root: &Path) -> Server {
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let web = root.join("web");
    std::fs::create_dir_all(web.join("assets")).unwrap();
    std::fs::write(web.join("index.html"), "<div id=\"root\"></div>").unwrap();
    std::fs::write(web.join("assets/app-1234.js"), "console.log(1)").unwrap();
    std::fs::create_dir_all(root.join("var")).unwrap();
    std::fs::write(
        root.join("var/gcs-config.json"),
        // Loopback only: a test that listens on 0.0.0.0 raises a firewall prompt.
        format!(
            r#"{{"http_port": {port}, "studio_link_listen": "127.0.0.1", "studio_link_port": 0, "transfer_port": 0, "web_dir": "web", "hostnames": ["gcs-pc"]}}"#
        ),
    )
    .unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_simi-gcs"))
        .args(["serve", "--root"])
        .arg(root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut server = Server { child, port };
    let deadline = Instant::now() + Duration::from_secs(30);
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(
            server.child.try_wait().unwrap().is_none(),
            "simi-gcs exited"
        );
        assert!(Instant::now() < deadline, "simi-gcs did not listen");
        std::thread::sleep(Duration::from_millis(50));
    }
    server
}

pub struct Reply {
    pub status: u16,
    pub head: String,
    pub body: String,
    /// `name=value` of a `Set-Cookie` header.
    pub cookie: Option<String>,
}

pub fn get(server: &Server, host: &str, path: &str) -> Reply {
    send(
        server,
        &format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n"),
        "",
    )
}

/// A request as the logged-in browser sends it, on `localhost`.
pub fn call(server: &Server, method: &str, path: &str, cookie: Option<&str>, body: &str) -> Reply {
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost:{}\r\n",
        server.port
    );
    if let Some(cookie) = cookie {
        head.push_str(&format!("Cookie: {cookie}\r\n"));
    }
    if !body.is_empty() {
        head.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    send(server, &head, body)
}

pub fn send(server: &Server, head: &str, body: &str) -> Reply {
    let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    write!(stream, "{head}Connection: close\r\n\r\n{body}").unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap();
    let cookie = head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("set-cookie").then(|| {
            value
                .trim()
                .split(';')
                .next()
                .unwrap_or_default()
                .to_owned()
        })
    });
    Reply {
        status: head[9..12].parse().unwrap(),
        head: head.to_ascii_lowercase(),
        body: body.to_owned(),
        cookie,
    }
}

pub fn json(reply: &Reply) -> serde_json::Value {
    serde_json::from_str(&reply.body).unwrap()
}

/// Creates the first admin with the install token the server wrote and returns its session cookie.
pub fn first_admin(server: &Server, root: &Path) -> String {
    let token = std::fs::read_to_string(root.join("var/install-token")).unwrap();
    let body = serde_json::json!({
        "username": "admin",
        "password": "correct horse battery staple",
        "install_token": token.trim(),
    });
    let reply = call(
        server,
        "POST",
        "/api/auth/v1/first-admin",
        None,
        &body.to_string(),
    );
    assert_eq!(reply.status, 201, "{}", reply.body);
    reply.cookie.expect("a session cookie")
}

pub fn login(server: &Server) -> String {
    let body =
        serde_json::json!({ "username": "admin", "password": "correct horse battery staple" });
    let reply = call(
        server,
        "POST",
        "/api/auth/v1/login",
        None,
        &body.to_string(),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    reply.cookie.expect("a session cookie")
}

pub fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(
            Instant::now() < deadline,
            "{what} did not happen within 20 s"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Signs up `name`, approves it as an operator with the `admin` session, and logs in as it.
pub fn operator_session(server: &Server, admin: &str, name: &str) -> String {
    let password = "operator password 1234";
    let signup =
        serde_json::json!({ "username": name, "password": password, "name": name, "contact": "x" });
    let asked = call(
        server,
        "POST",
        "/api/auth/v1/signup",
        None,
        &signup.to_string(),
    );
    assert_eq!(asked.status, 201, "{}", asked.body);
    let directory = json(&call(server, "GET", "/api/auth/v1/users", Some(admin), ""));
    let id = directory["signup_requests"][0]["id"].as_i64().unwrap();
    let path = format!("/api/auth/v1/signup-requests/{id}/approve");
    let approved = call(server, "POST", &path, Some(admin), "");
    assert_eq!(approved.status, 201, "{}", approved.body);
    let login = serde_json::json!({ "username": name, "password": password });
    let reply = call(
        server,
        "POST",
        "/api/auth/v1/login",
        None,
        &login.to_string(),
    );
    assert_eq!(reply.status, 200, "{}", reply.body);
    reply.cookie.unwrap()
}
