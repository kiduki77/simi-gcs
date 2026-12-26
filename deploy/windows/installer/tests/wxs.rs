//! A static read of `simi-gcs.wxs` (G8-04 X1-X5).

use std::collections::BTreeSet;
use std::path::Path;

use roxmltree::{Document, Node};
use sha1::{Digest, Sha1};

fn repo_file(path: &str) -> String {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join(path);
    std::fs::read_to_string(&file).unwrap_or_else(|error| panic!("{}: {error}", file.display()))
}

fn wxs() -> String {
    repo_file("simi-gcs.wxs")
}

fn elements<'a, 'input>(doc: &'a Document<'input>, name: &str) -> Vec<Node<'a, 'input>> {
    doc.descendants()
        .filter(|node| node.is_element() && node.tag_name().name() == name)
        .collect()
}

fn children<'a, 'input>(node: Node<'a, 'input>, name: &str) -> Vec<Node<'a, 'input>> {
    node.descendants()
        .filter(|child| child.is_element() && child.tag_name().name() == name)
        .collect()
}

fn attr<'a>(node: Node<'a, '_>, name: &str) -> Option<&'a str> {
    node.attribute(name)
}

fn property<'a>(doc: &'a Document<'_>, id: &str) -> Option<&'a str> {
    elements(doc, "Property")
        .into_iter()
        .find(|node| attr(*node, "Id") == Some(id))
        .and_then(|node| attr(node, "Value"))
}

/// The literal `pub const SERVICE_NAME: &str = "...";` of the shell.
fn shell_service_name() -> String {
    let pipe = repo_file("../../../apps/simi-gcs-shell/src/pipe.rs");
    let line = pipe
        .lines()
        .find(|line| line.contains("SERVICE_NAME: &str"))
        .expect("the shell names its service");
    line.split('"').nth(1).unwrap().to_owned()
}

/// `S-1-5-80-...` of a service, from its name, as Windows derives it.
fn service_sid(name: &str) -> String {
    let utf16: Vec<u8> = name
        .to_uppercase()
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let digest = Sha1::digest(&utf16);
    let parts: Vec<String> = digest
        .chunks(4)
        .map(|part| u32::from_le_bytes(part.try_into().unwrap()).to_string())
        .collect();
    format!("S-1-5-80-{}", parts.join("-"))
}

struct Ace {
    kind: String,
    flags: String,
    rights: String,
    sid: String,
}

/// The DACL of an SDDL string: whether it is protected, and its ACEs.
fn dacl(sddl: &str) -> (bool, Vec<Ace>) {
    let dacl = &sddl[sddl
        .find("D:")
        .unwrap_or_else(|| panic!("no DACL in {sddl}"))
        + 2..];
    let dacl = dacl.split("S:").next().unwrap();
    let flags = &dacl[..dacl.find('(').unwrap_or(dacl.len())];
    let aces = dacl
        .split('(')
        .skip(1)
        .map(|ace| {
            let parts: Vec<&str> = ace.trim_end_matches(')').split(';').collect();
            assert_eq!(parts.len(), 6, "ACE {ace} of {sddl}");
            Ace {
                kind: parts[0].into(),
                flags: parts[1].into(),
                rights: parts[2].into(),
                sid: parts[5].into(),
            }
        })
        .collect();
    (flags.contains('P'), aces)
}

fn right_tokens(rights: &str) -> Vec<String> {
    assert!(!rights.starts_with("0x"), "{rights}: name the rights");
    rights
        .as_bytes()
        .chunks(2)
        .map(|pair| String::from_utf8(pair.to_vec()).unwrap())
        .collect()
}

/// The access mask of a file ACE's rights.
fn file_mask(rights: &str) -> u32 {
    if let Some(hex) = rights.strip_prefix("0x") {
        return u32::from_str_radix(hex, 16).unwrap();
    }
    right_tokens(rights)
        .iter()
        .map(|token| match token.as_str() {
            "FA" => 0x001f_01ff,
            "FR" => 0x0012_0089,
            "FW" => 0x0012_0116,
            "FX" => 0x0012_00a0,
            "SD" => 0x0001_0000,
            "RC" => 0x0002_0000,
            "WD" => 0x0004_0000,
            "WO" => 0x0008_0000,
            other => panic!("file right {other}"),
        })
        .fold(0, |mask, right| mask | right)
}

fn service_install<'a, 'input>(doc: &'a Document<'input>) -> Node<'a, 'input> {
    let installs = elements(doc, "ServiceInstall");
    assert_eq!(installs.len(), 1, "one service");
    installs[0]
}

#[test]
fn service_definition() {
    let text = wxs();
    let doc = Document::parse(&text).unwrap();
    let name = shell_service_name();
    assert_eq!(name, "SimiGCS");
    let server = repo_file("../../../apps/simi-gcs/src/service.rs");
    assert!(
        server.contains(&format!("\"{name}\"")),
        "the server's SCM entry names {name}"
    );

    let service = service_install(&doc);
    assert_eq!(attr(service, "Name"), Some(name.as_str()));
    assert_eq!(attr(service, "Account"), Some(r"NT SERVICE\SimiGCS"));
    assert_eq!(attr(service, "Start"), Some("auto"));
    assert_eq!(attr(service, "Type"), Some("ownProcess"));
    let arguments = attr(service, "Arguments").unwrap_or_default();
    assert_eq!(arguments, r#"service --root "[INSTALLDIR].""#);
    assert!(!arguments.contains("\\\""), "{arguments}");

    const UTIL: &str = "http://wixtoolset.org/schemas/v4/wxs/util";
    assert!(
        children(service, "ServiceConfigFailureActions").is_empty(),
        "MsiServiceConfigFailureActions cannot set a restart action (error 1939)"
    );
    let (restart, config): (Vec<Node>, Vec<Node>) = children(service, "ServiceConfig")
        .into_iter()
        .partition(|node| node.tag_name().namespace() == Some(UTIL));
    assert_eq!(restart.len(), 1, "failure actions under the service");
    for attribute in [
        "FirstFailureActionType",
        "SecondFailureActionType",
        "ThirdFailureActionType",
    ] {
        assert_eq!(
            attr(restart[0], attribute),
            Some("restart"),
            "restart after every failure, the last repeating"
        );
    }
    assert_eq!(attr(restart[0], "RestartServiceDelayInSeconds"), Some("5"));
    assert_eq!(attr(restart[0], "ResetPeriodInDays"), Some("1"));
    assert_eq!(config.len(), 1, "service config under the service");
    assert_eq!(
        attr(config[0], "FailureActionsWhen"),
        Some("failedToStopOrReturnedError"),
        "an exit 75 or 1 takes the failure actions"
    );
    assert_eq!(attr(config[0], "PreShutdownDelay"), Some("60000"));

    let permissions = children(service, "PermissionEx");
    assert_eq!(permissions.len(), 1, "the service's own SDDL");
    let (_, aces) = dacl(attr(permissions[0], "Sddl").unwrap());
    let interactive: Vec<&Ace> = aces.iter().filter(|ace| ace.sid == "IU").collect();
    assert_eq!(interactive.len(), 1);
    assert_eq!(interactive[0].kind, "A");
    let rights = right_tokens(&interactive[0].rights);
    for right in ["RP", "LC"] {
        assert!(
            rights.iter().any(|have| have == right),
            "operators start and query: {rights:?}"
        );
    }
    assert!(
        !rights.iter().any(|have| have == "WP"),
        "operators never stop it: {rights:?}"
    );

    let controls: Vec<Node> = elements(&doc, "ServiceControl")
        .into_iter()
        .filter(|control| attr(*control, "Name") == Some(name.as_str()))
        .collect();
    assert_eq!(controls.len(), 1);
    assert_eq!(attr(controls[0], "Start"), Some("install"));
    assert_eq!(attr(controls[0], "Stop"), Some("uninstall"));
    assert_eq!(attr(controls[0], "Remove"), Some("uninstall"));
    assert_eq!(attr(controls[0], "Wait"), Some("yes"));
}

/// The installed file name a firewall exception admits.
fn program_name(doc: &Document<'_>, exception: Node<'_, '_>) -> String {
    let file_name = |id: &str| {
        let file = elements(doc, "File")
            .into_iter()
            .find(|file| attr(*file, "Id") == Some(id))
            .unwrap_or_else(|| panic!("no File {id}"));
        attr(file, "Name")
            .or_else(|| attr(file, "Source"))
            .unwrap()
            .to_owned()
    };
    let path = if let Some(program) = attr(exception, "Program") {
        match program.strip_prefix("[#") {
            Some(id) => file_name(id.trim_end_matches(']')),
            None => program.to_owned(),
        }
    } else if let Some(id) = attr(exception, "File") {
        file_name(id)
    } else {
        let file = exception
            .ancestors()
            .find(|node| node.tag_name().name() == "File")
            .expect("an exception names its program");
        attr(file, "Name")
            .or_else(|| attr(file, "Source"))
            .unwrap()
            .to_owned()
    };
    path.rsplit(['\\', '/', ']'])
        .next()
        .unwrap()
        .to_ascii_lowercase()
}

#[test]
fn firewall_rules_table() {
    let text = wxs();
    let doc = Document::parse(&text).unwrap();
    assert_eq!(
        property(&doc, "SIMI_FW_PROFILES"),
        Some("3"),
        "Domain and Private"
    );
    let mut rules = BTreeSet::new();
    for exception in elements(&doc, "FirewallException") {
        assert_eq!(attr(exception, "Profile"), Some("[SIMI_FW_PROFILES]"));
        assert_eq!(attr(exception, "Grouping"), Some("Simi GCS"));
        assert_ne!(attr(exception, "Outbound"), Some("yes"));
        assert!(
            attr(exception, "Action").is_none_or(|action| action == "allow"),
            "allow rules only"
        );
        let component = exception
            .ancestors()
            .find(|node| node.tag_name().name() == "Component")
            .expect("a rule belongs to a component");
        assert_ne!(
            attr(component, "Permanent"),
            Some("yes"),
            "removed on uninstall"
        );
        let program = program_name(&doc, exception);
        let protocol = attr(exception, "Protocol")
            .expect("a protocol")
            .to_ascii_lowercase();
        let remote = match attr(exception, "Scope") {
            Some(scope) => scope.to_ascii_lowercase(),
            None => {
                let addresses: Vec<String> = children(exception, "RemoteAddress")
                    .into_iter()
                    .map(|address| {
                        attr(address, "Value")
                            .map(str::to_owned)
                            .or_else(|| address.text().map(str::to_owned))
                            .unwrap_or_default()
                            .to_ascii_lowercase()
                    })
                    .collect();
                if addresses.is_empty() {
                    "any".to_owned()
                } else {
                    addresses.join(",")
                }
            }
        };
        let ports = attr(exception, "Port").expect("a port");
        for port in ports.split(',') {
            rules.insert((
                program.clone(),
                protocol.clone(),
                port.trim().to_owned(),
                remote.clone(),
            ));
        }
    }
    let expected: BTreeSet<(String, String, String, String)> = [
        ("simi-gcs.exe", "tcp", "8000", "any"),
        ("simi-gcs.exe", "tcp", "8010", "any"),
        ("simi-gcs.exe", "tcp", "8443", "any"),
        ("simi-gcs.exe", "udp", "14600-14849", "any"),
        ("simi-gcs.exe", "udp", "14549", "localsubnet"),
        ("mediamtx.exe", "tcp", "8554", "any"),
        ("mediamtx.exe", "tcp", "8889", "any"),
        ("mediamtx.exe", "udp", "8189", "any"),
    ]
    .into_iter()
    .map(|(program, protocol, port, remote)| {
        (
            program.to_owned(),
            protocol.to_owned(),
            port.to_owned(),
            remote.to_owned(),
        )
    })
    .collect();
    assert_eq!(rules, expected);
}

/// The directory a component installs to.
fn component_directory<'a>(component: Node<'a, '_>) -> Option<&'a str> {
    if let Some(directory) = attr(component, "Directory") {
        return Some(directory);
    }
    component
        .ancestors()
        .skip(1)
        .find_map(|node| match node.tag_name().name() {
            "ComponentGroup" => attr(node, "Directory"),
            "Directory" | "DirectoryRef" | "StandardDirectory" => attr(node, "Id"),
            _ => None,
        })
}

#[test]
fn operator_data_private_and_kept() {
    let text = wxs();
    let doc = Document::parse(&text).unwrap();
    let install_dir = elements(&doc, "Directory")
        .into_iter()
        .find(|node| attr(*node, "Id") == Some("INSTALLDIR"))
        .expect("an INSTALLDIR directory");
    let service = service_sid("SimiGCS");
    assert_eq!(
        service,
        "S-1-5-80-4150614476-1324284405-4281217620-287472893-98211012"
    );
    assert!(
        elements(&doc, "RemoveFolderEx").is_empty(),
        "no recursive delete anywhere"
    );
    for name in ["var", "logs"] {
        let directory = install_dir
            .children()
            .find(|node| node.tag_name().name() == "Directory" && attr(*node, "Name") == Some(name))
            .unwrap_or_else(|| panic!("INSTALLDIR has {name}/"));
        let id = attr(directory, "Id").unwrap_or_else(|| panic!("{name}/ has an Id"));
        let components: Vec<Node> = elements(&doc, "Component")
            .into_iter()
            .filter(|component| component_directory(*component) == Some(id))
            .collect();
        assert!(!components.is_empty(), "{name}/ is created");
        for component in &components {
            assert!(
                children(*component, "File").is_empty(),
                "the MSI owns no file in {name}/"
            );
            assert!(children(*component, "RemoveFile").is_empty());
        }
        for remove in elements(&doc, "RemoveFile") {
            assert_ne!(attr(remove, "Directory"), Some(id), "{name}/");
            assert_ne!(attr(remove, "Property"), Some(id), "{name}/");
        }
        let sddls: Vec<&str> = components
            .iter()
            .flat_map(|component| children(*component, "CreateFolder"))
            .flat_map(|folder| children(folder, "PermissionEx"))
            .filter_map(|permission| attr(permission, "Sddl"))
            .collect();
        assert_eq!(sddls.len(), 1, "{name}/ gets one SDDL");
        let (protected, aces) = dacl(sddls[0]);
        assert!(protected, "{name}/ inherits nothing from Program Files");
        let mut grants: Vec<(String, u32)> = aces
            .iter()
            .map(|ace| {
                assert_eq!(ace.kind, "A", "{name}/");
                assert!(
                    ace.flags.contains("OI") && ace.flags.contains("CI"),
                    "{name}/ passes its ACEs to files and folders: {}",
                    ace.flags
                );
                (ace.sid.clone(), file_mask(&ace.rights))
            })
            .collect();
        grants.sort();
        let mut expected = vec![
            ("BA".to_owned(), 0x001f_01ff),
            ("SY".to_owned(), 0x001f_01ff),
            (service.clone(), 0x0013_01bf),
        ];
        expected.sort();
        assert_eq!(
            grants, expected,
            "{name}/: SYSTEM, Administrators, the service"
        );
    }
}

fn lock_check_action<'a, 'input>(doc: &'a Document<'input>) -> Node<'a, 'input> {
    let command = r#""[INSTALLDIR]simi-gcs.exe" lock-check --root "[INSTALLDIR].""#;
    let actions: Vec<Node> = elements(doc, "CustomAction")
        .into_iter()
        .filter(|action| attr(*action, "ExeCommand") == Some(command))
        .collect();
    assert_eq!(actions.len(), 1, "one action runs {command}");
    actions[0]
}

/// The standard `InstallExecuteSequence` numbers of the actions a lock-check sits between.
const INSTALL_INITIALIZE: u32 = 1500;
const STOP_SERVICES: u32 = 1900;

#[test]
fn lock_check_precedes_any_stop() {
    let text = wxs();
    let doc = Document::parse(&text).unwrap();
    assert_eq!(property(&doc, "MSIRESTARTMANAGERCONTROL"), Some("Disable"));
    assert!(
        elements(&doc, "CloseApplication").is_empty(),
        "no install step closes a program"
    );
    for control in elements(&doc, "ServiceControl") {
        assert!(
            attr(control, "Stop").is_none_or(|stop| stop == "uninstall"),
            "no service is stopped on install"
        );
    }

    let action = lock_check_action(&doc);
    assert_eq!(attr(action, "Execute"), Some("deferred"));
    assert_eq!(attr(action, "Impersonate"), Some("no"));
    assert!(
        attr(action, "Return").is_none_or(|result| result == "check"),
        "its exit code is checked"
    );
    let id = attr(action, "Id").unwrap();
    let scheduled: Vec<Node> = elements(&doc, "Custom")
        .into_iter()
        .filter(|custom| attr(*custom, "Action") == Some(id))
        .collect();
    assert_eq!(scheduled.len(), 1);
    let custom = scheduled[0];
    assert_eq!(
        custom.parent_element().unwrap().tag_name().name(),
        "InstallExecuteSequence"
    );
    let condition: Vec<&str> = attr(custom, "Condition")
        .unwrap_or_default()
        .split_whitespace()
        .collect();
    assert_eq!(condition, ["Installed", "AND", "SIMI_GCS_EXE"]);
    let placed = attr(custom, "After") == Some("InstallInitialize")
        || attr(custom, "Before") == Some("StopServices")
        || attr(custom, "Sequence")
            .and_then(|number| number.parse::<u32>().ok())
            .is_some_and(|number| INSTALL_INITIALIZE < number && number < STOP_SERVICES);
    assert!(placed, "after InstallInitialize and before StopServices");

    let upgrades = elements(&doc, "MajorUpgrade");
    assert_eq!(upgrades.len(), 1);
    assert_eq!(
        attr(upgrades[0], "Schedule"),
        Some("afterInstallValidate"),
        "the old package's own lock-check guards its removal"
    );
    assert!(attr(upgrades[0], "DowngradeErrorMessage").is_some_and(|message| !message.is_empty()));
    assert_ne!(attr(upgrades[0], "AllowDowngrades"), Some("yes"));
}

#[test]
fn damaged_install_is_repairable() {
    let text = wxs();
    let doc = Document::parse(&text).unwrap();
    let property = elements(&doc, "Property")
        .into_iter()
        .find(|node| attr(*node, "Id") == Some("SIMI_GCS_EXE"))
        .expect("SIMI_GCS_EXE is searched for");
    let searches = children(property, "FileSearch");
    assert_eq!(searches.len(), 1);
    assert_eq!(attr(searches[0], "Name"), Some("simi-gcs.exe"));
    let directory = searches[0]
        .ancestors()
        .find(|node| node.tag_name().name() == "DirectorySearch")
        .expect("the search looks in a directory");
    assert_eq!(
        attr(directory, "Path").map(|path| path.trim_end_matches('\\')),
        Some("[ProgramFiles64Folder]Simi GCS")
    );
    assert!(
        attr(directory, "Depth").is_none_or(|depth| depth == "0"),
        "only the install folder itself"
    );
    let action = lock_check_action(&doc);
    let id = attr(action, "Id").unwrap();
    let custom = elements(&doc, "Custom")
        .into_iter()
        .find(|custom| attr(*custom, "Action") == Some(id))
        .expect("the lock-check is scheduled");
    assert!(
        attr(custom, "Condition")
            .unwrap_or_default()
            .split_whitespace()
            .any(|word| word == "SIMI_GCS_EXE"),
        "an absent exe skips the check"
    );
}
