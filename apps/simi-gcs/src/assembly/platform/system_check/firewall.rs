//! Whether the host firewall lets other PCs reach the ports this GCS listens on. Windows reads
//! its profiles and inbound rules from the registry with `reg query`; nothing is ever changed.
//! Linux firewalls are readable only by root, so the row says it could not tell.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::json;

use super::{CheckCode, CheckResult, Protocol, WatchedPort};

/// The enabled inbound rules, as far as this GCS cares.
#[derive(Debug, Default)]
pub struct Rules {
    /// Some firewall profile is on.
    pub any_profile_on: bool,
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub allow: bool,
    /// `None` is any protocol.
    pub protocol: Option<Protocol>,
    /// `None` is any port.
    pub ports: Option<Vec<(u16, u16)>>,
    /// `None` is any program.
    pub program: Option<String>,
}

impl Rule {
    fn covers(&self, protocol: Protocol, port: u16, exe: &Path) -> bool {
        self.protocol.is_none_or(|own| own == protocol)
            && self.ports.as_ref().is_none_or(|ranges| {
                ranges
                    .iter()
                    .any(|&(first, last)| (first..=last).contains(&port))
            })
            && self
                .program
                .as_ref()
                .is_none_or(|program| same_path(program, exe))
    }
}

/// Windows paths ignore case.
fn same_path(program: &str, exe: &Path) -> bool {
    if cfg!(windows) {
        program.eq_ignore_ascii_case(&exe.to_string_lossy())
    } else {
        Path::new(program) == exe
    }
}

/// Why the rules could not be read: `unsupported_os`, `tool_failed`, or `unreadable_answer`.
pub type Unreadable = &'static str;

/// Where Windows keeps the firewall's own settings and rules. Any user may read them, and the
/// stored form names nothing in the OS language.
#[cfg(windows)]
const LOCAL: &str =
    r"HKLM\SYSTEM\CurrentControlSet\Services\SharedAccess\Parameters\FirewallPolicy";
/// Group Policy's settings and rules, which win over the local ones. Usually absent.
#[cfg(windows)]
const POLICY: &str = r"HKLM\SOFTWARE\Policies\Microsoft\WindowsFirewall";

#[cfg(windows)]
pub async fn read() -> Result<Rules, Unreadable> {
    let local = super::run_tool("reg", &["query", LOCAL, "/s"])
        .await
        .map_err(|error| {
            tracing::warn!(%error, "the firewall rules could not be read");
            "tool_failed"
        })?;
    let policy = super::run_tool("reg", &["query", POLICY, "/s"])
        .await
        .unwrap_or_default();
    parse(&local, &policy).ok_or("unreadable_answer")
}

#[cfg(not(windows))]
pub async fn read() -> Result<Rules, Unreadable> {
    Err("unsupported_os")
}

/// `reg query /s` prints each key's path on its own line, then `    <name>    <type>    <data>`
/// per value. Answers `(key, name, data)`.
#[cfg_attr(not(windows), allow(dead_code))]
fn values(text: &str) -> Vec<(&str, &str, &str)> {
    let mut key = "";
    let mut out = Vec::new();
    for line in text.lines() {
        if line.starts_with("HKEY_") {
            key = line.trim();
            continue;
        }
        let mut parts = line.trim().splitn(3, "    ");
        if let (Some(name), Some(_kind), Some(data)) = (parts.next(), parts.next(), parts.next()) {
            out.push((key, name.trim(), data.trim()));
        }
    }
    out
}

#[cfg_attr(not(windows), allow(dead_code))]
const PROFILES: [(&str, &str); 3] = [
    ("DomainProfile", "DomainProfile"),
    ("StandardProfile", "PrivateProfile"),
    ("PublicProfile", "PublicProfile"),
];

#[cfg_attr(not(windows), allow(dead_code))]
fn parse(local: &str, policy: &str) -> Option<Rules> {
    let local = values(local);
    let policy = values(policy);
    if local.is_empty() {
        return None;
    }
    let enabled = |values: &[(&str, &str, &str)], profile: &str| {
        values
            .iter()
            .find(|(key, name, _)| {
                key.ends_with(&format!(r"\{profile}")) && *name == "EnableFirewall"
            })
            .map(|(_, _, data)| *data != "0x0")
    };
    // A profile with no setting is on, as in a fresh Windows.
    let any_profile_on = PROFILES.iter().any(|(own, policy_name)| {
        enabled(&policy, policy_name)
            .or_else(|| enabled(&local, own))
            .unwrap_or(true)
    });
    let rules = local
        .iter()
        .chain(&policy)
        // Not `RestrictedServices\..\FirewallRules`, which hold service hardening rules.
        .filter(|(key, _, _)| {
            key.ends_with(r"FirewallPolicy\FirewallRules")
                || key.ends_with(r"WindowsFirewall\FirewallRules")
        })
        .filter_map(|(_, _, data)| rule(data))
        .collect();
    Some(Rules {
        any_profile_on,
        rules,
    })
}

/// `v2.33|Action=Allow|Active=TRUE|Dir=In|Protocol=17|LPort=14549|App=...|Name=...|`. An inbound,
/// active rule that can carry TCP or UDP, or none. A rule for one service (`Svc`) or one Store
/// app (`PFN`) never applies to this GCS.
#[cfg_attr(not(windows), allow(dead_code))]
fn rule(data: &str) -> Option<Rule> {
    let mut allow = None;
    let mut active = false;
    let mut inbound = false;
    let mut protocol = Some(None);
    let mut ports: Vec<String> = Vec::new();
    let mut program = None;
    for field in data.split('|') {
        let Some((name, value)) = field.split_once('=') else {
            continue;
        };
        match name {
            "Action" => allow = Some(value == "Allow"),
            "Active" => active = value == "TRUE",
            "Dir" => inbound = value == "In",
            "Protocol" => {
                protocol = match value {
                    "6" => Some(Some(Protocol::Tcp)),
                    "17" => Some(Some(Protocol::Udp)),
                    // ICMP and the like never carry these ports.
                    _ => None,
                }
            }
            "LPort" | "LPort2_10" => ports.push(value.to_owned()),
            "App" => program = Some(expand(value)),
            "Svc" | "PFN" => return None,
            _ => {}
        }
    }
    if !(active && inbound) {
        return None;
    }
    Some(Rule {
        allow: allow?,
        protocol: protocol?,
        ports: port_ranges(&ports),
        program,
    })
}

/// `%SystemRoot%\x.exe` with the variable's value; an unknown variable stays as written.
#[cfg_attr(not(windows), allow(dead_code))]
fn expand(path: &str) -> String {
    let mut out = String::new();
    let mut rest = path;
    while let Some(start) = rest.find('%') {
        let Some(len) = rest[start + 1..].find('%') else {
            break;
        };
        let name = &rest[start + 1..start + 1 + len];
        out.push_str(&rest[..start]);
        match std::env::var(name) {
            Ok(value) => out.push_str(&value),
            Err(_) => out.push_str(&rest[start..start + len + 2]),
        }
        rest = &rest[start + len + 2..];
    }
    out.push_str(rest);
    out
}

/// `None` for any port. Keywords such as `RPC` name no port of ours and drop out.
fn port_ranges(tokens: &[String]) -> Option<Vec<(u16, u16)>> {
    if tokens.is_empty() || tokens.iter().any(|token| token.eq_ignore_ascii_case("any")) {
        return None;
    }
    Some(
        tokens
            .iter()
            .filter_map(|token| match token.split_once('-') {
                Some((first, last)) => {
                    Some((first.trim().parse().ok()?, last.trim().parse().ok()?))
                }
                None => token.trim().parse().ok().map(|port| (port, port)),
            })
            .collect(),
    )
}

const LISTED_PORTS: usize = 10;

pub fn checks(watched: &[WatchedPort], rules: Result<Rules, Unreadable>) -> Vec<CheckResult> {
    let inbound: Vec<&WatchedPort> = watched.iter().filter(|port| port.inbound).collect();
    if inbound.is_empty() {
        return Vec::new();
    }
    let rules = match rules {
        Ok(rules) => rules,
        Err(reason) => {
            return vec![CheckResult::new(
                CheckCode::FirewallUnknown,
                json!({ "reason": reason }),
            )];
        }
    };
    if !rules.any_profile_on {
        return vec![CheckResult::new(CheckCode::FirewallOff, json!({}))];
    }
    let exe = std::env::current_exe().unwrap_or_default();
    inbound
        .into_iter()
        .map(|port| check(port, &rules.rules, &exe))
        .collect()
}

fn check(port: &WatchedPort, rules: &[Rule], exe: &Path) -> CheckResult {
    let mut blocked = BTreeSet::new();
    let mut uncovered = BTreeSet::new();
    for number in port.first..=port.last {
        let applies = |allow: bool| {
            rules
                .iter()
                .any(|rule| rule.allow == allow && rule.covers(port.protocol, number, exe))
        };
        // A block rule wins over any allow rule on Windows.
        if applies(false) {
            blocked.insert(number);
        } else if !applies(true) {
            uncovered.insert(number);
        }
    }
    let mut params = json!({
        "role": port.role, "protocol": port.protocol, "first": port.first, "last": port.last,
    });
    let code = if !blocked.is_empty() {
        params["blocked"] = json!(blocked.into_iter().take(LISTED_PORTS).collect::<Vec<_>>());
        CheckCode::FirewallBlocks
    } else if !uncovered.is_empty() {
        params["uncovered"] = json!(uncovered.into_iter().take(LISTED_PORTS).collect::<Vec<_>>());
        CheckCode::FirewallNoRule
    } else {
        CheckCode::FirewallAllows
    };
    CheckResult::new(code, params)
}

#[cfg(test)]
mod tests {
    use super::super::PortRole;
    use super::*;

    fn beacon() -> WatchedPort {
        WatchedPort {
            role: PortRole::Beacon,
            protocol: Protocol::Udp,
            first: 14549,
            last: 14549,
            inbound: true,
        }
    }

    fn mavlink() -> WatchedPort {
        WatchedPort {
            role: PortRole::Mavlink,
            protocol: Protocol::Udp,
            first: 14600,
            last: 14609,
            inbound: true,
        }
    }

    const LOCAL: &str = "
HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Services\\SharedAccess\\Parameters\\FirewallPolicy\\DomainProfile
    EnableFirewall    REG_DWORD    0x0

HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Services\\SharedAccess\\Parameters\\FirewallPolicy\\StandardProfile
    EnableFirewall    REG_DWORD    0x1

HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Services\\SharedAccess\\Parameters\\FirewallPolicy\\FirewallRules
    a    REG_SZ    v2.33|Action=Allow|Active=TRUE|Dir=In|Protocol=17|LPort=14549|LPort=14600-14604|Name=GCS 비컨|
    b    REG_SZ    v2.33|Action=Block|Active=TRUE|Dir=In|Protocol=17|LPort=14609|Name=b|
    c    REG_SZ    v2.33|Action=Allow|Active=TRUE|Dir=In|App=C:\\Other\\other.exe|Name=c|
    d    REG_SZ    v2.33|Action=Allow|Active=TRUE|Dir=In|Protocol=1|Name=icmp|
    e    REG_SZ    v2.33|Action=Allow|Active=FALSE|Dir=In|Protocol=17|LPort=14605|Name=off|
    f    REG_SZ    v2.33|Action=Allow|Active=TRUE|Dir=Out|Protocol=17|LPort=14606|Name=out|
    g    REG_SZ    v2.33|Action=Block|Active=TRUE|Dir=In|Svc=fdphost|Name=one service|
    h    REG_SZ    v2.33|Action=Block|Active=TRUE|Dir=In|PFN=Some_app|Name=store app|

HKEY_LOCAL_MACHINE\\SYSTEM\\CurrentControlSet\\Services\\SharedAccess\\Parameters\\FirewallPolicy\\RestrictedServices\\AppIso\\FirewallRules
    i    REG_SZ    v2.33|Action=Block|Active=TRUE|Dir=In|Name=hardening|
";

    #[test]
    fn registry_rules_and_profiles() {
        let rules = parse(LOCAL, "").unwrap();
        assert!(rules.any_profile_on);
        assert_eq!(
            rules.rules,
            [
                Rule {
                    allow: true,
                    protocol: Some(Protocol::Udp),
                    ports: Some(vec![(14549, 14549), (14600, 14604)]),
                    program: None,
                },
                Rule {
                    allow: false,
                    protocol: Some(Protocol::Udp),
                    ports: Some(vec![(14609, 14609)]),
                    program: None,
                },
                Rule {
                    allow: true,
                    protocol: None,
                    ports: None,
                    program: Some("C:\\Other\\other.exe".into()),
                },
            ]
        );
        let checks = checks(&[beacon(), mavlink()], Ok(rules));
        assert_eq!(checks[0].code, CheckCode::FirewallAllows);
        assert_eq!(checks[1].code, CheckCode::FirewallBlocks);
        assert_eq!(checks[1].params["blocked"], json!([14609]));

        let policy = "
HKEY_LOCAL_MACHINE\\SOFTWARE\\Policies\\Microsoft\\WindowsFirewall\\PrivateProfile
    EnableFirewall    REG_DWORD    0x0
HKEY_LOCAL_MACHINE\\SOFTWARE\\Policies\\Microsoft\\WindowsFirewall\\PublicProfile
    EnableFirewall    REG_DWORD    0x0
";
        assert!(
            !parse(LOCAL, policy).unwrap().any_profile_on,
            "policy turns off what the local settings leave on"
        );
        assert!(parse("", "").is_none());
    }

    #[test]
    fn variables_in_program_paths_expand() {
        let root = std::env::var("SystemRoot").unwrap_or_default();
        if !root.is_empty() {
            assert_eq!(expand(r"%SystemRoot%\x.exe"), format!(r"{root}\x.exe"));
        }
        assert_eq!(expand("%NO_SUCH_VAR_G305%/x"), "%NO_SUCH_VAR_G305%/x");
        assert_eq!(expand("plain"), "plain");
    }

    #[test]
    fn ports_no_rule_allows_are_listed() {
        let rules = Rules {
            any_profile_on: true,
            rules: vec![Rule {
                allow: true,
                protocol: Some(Protocol::Udp),
                ports: Some(vec![(14600, 14607)]),
                program: None,
            }],
        };
        let checks = checks(&[mavlink()], Ok(rules));
        assert_eq!(checks[0].code, CheckCode::FirewallNoRule);
        assert_eq!(checks[0].params["uncovered"], json!([14608, 14609]));
    }

    #[test]
    fn a_rule_for_this_program_covers_every_port() {
        let exe = std::env::current_exe().unwrap();
        let rules = Rules {
            any_profile_on: true,
            rules: vec![Rule {
                allow: true,
                protocol: None,
                ports: None,
                program: Some(exe.to_string_lossy().to_uppercase()),
            }],
        };
        assert_eq!(
            checks(&[beacon()], Ok(rules))[0].code,
            if cfg!(windows) {
                CheckCode::FirewallAllows
            } else {
                CheckCode::FirewallNoRule
            }
        );
    }

    #[test]
    fn off_unknown_and_nothing_inbound() {
        let off = Rules::default();
        assert_eq!(checks(&[beacon()], Ok(off))[0].code, CheckCode::FirewallOff);
        assert_eq!(
            checks(&[beacon()], Err("tool_failed"))[0].params["reason"],
            "tool_failed"
        );
        let local = WatchedPort {
            inbound: false,
            ..beacon()
        };
        assert!(checks(&[local], Err("tool_failed")).is_empty());
    }
}
