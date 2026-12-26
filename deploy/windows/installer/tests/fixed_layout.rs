//! The install layout is fixed (design G8-04 section 5 Layout, section 6). A command-line
//! `INSTALLDIR`, `VARDIR` or `LOGSDIR` would move the install away from where X5 looks for
//! `simi-gcs.exe`, and repair, uninstall and a major upgrade would then skip the lock-check.

use std::path::Path;

use roxmltree::{Document, Node};

const ROOT: &str = "[ProgramFiles64Folder]";

fn wxs() -> String {
    let file = Path::new(env!("CARGO_MANIFEST_DIR")).join("simi-gcs.wxs");
    std::fs::read_to_string(&file).unwrap_or_else(|error| panic!("{}: {error}", file.display()))
}

fn is_public(id: &str) -> bool {
    !id.chars().any(|c| c.is_ascii_lowercase())
}

/// `[ProgramFiles64Folder]Simi GCS\var\` for the `var` directory, from the nesting.
fn fixed_path(directory: Node<'_, '_>) -> String {
    let mut names: Vec<&str> = directory
        .ancestors()
        .take_while(|node| node.tag_name().name() == "Directory")
        .map(|node| node.attribute("Name").expect("a named directory"))
        .collect();
    names.reverse();
    let top = directory
        .ancestors()
        .find(|node| node.tag_name().name() == "StandardDirectory")
        .expect("every directory hangs off a standard directory");
    assert_eq!(top.attribute("Id"), Some("ProgramFiles64Folder"));
    format!("{ROOT}{}\\", names.join("\\"))
}

#[test]
fn every_public_directory_is_pinned() {
    let text = wxs();
    let doc = Document::parse(&text).unwrap();
    let directories: Vec<Node> = doc
        .descendants()
        .filter(|node| node.is_element() && node.tag_name().name() == "Directory")
        .filter(|node| node.attribute("Id").is_some_and(is_public))
        .collect();
    let ids: Vec<&str> = directories
        .iter()
        .map(|node| node.attribute("Id").unwrap())
        .collect();
    assert_eq!(ids, ["INSTALLDIR", "VARDIR", "LOGSDIR"]);
    for directory in directories {
        let id = directory.attribute("Id").unwrap();
        let sets: Vec<Node> = doc
            .descendants()
            .filter(|node| node.is_element() && node.tag_name().name() == "SetDirectory")
            .filter(|node| node.attribute("Id") == Some(id))
            .collect();
        assert_eq!(sets.len(), 1, "{id} is set once");
        let set = sets[0];
        assert_eq!(
            set.attribute("Value"),
            Some(fixed_path(directory).as_str()),
            "{id}"
        );
        assert_eq!(
            set.attribute("Sequence"),
            Some("both"),
            "{id} is pinned in a /qn install too"
        );
        assert!(
            set.attribute("Condition").is_none(),
            "{id} is pinned unconditionally"
        );
    }
}

#[test]
fn install_dir_is_where_the_lock_check_looks() {
    let text = wxs();
    let doc = Document::parse(&text).unwrap();
    let search = doc
        .descendants()
        .find(|node| node.is_element() && node.tag_name().name() == "DirectorySearch")
        .expect("X5 searches a directory");
    let set = doc
        .descendants()
        .find(|node| {
            node.is_element()
                && node.tag_name().name() == "SetDirectory"
                && node.attribute("Id") == Some("INSTALLDIR")
        })
        .expect("INSTALLDIR is pinned");
    assert_eq!(
        set.attribute("Value").unwrap().trim_end_matches('\\'),
        search.attribute("Path").unwrap().trim_end_matches('\\'),
    );
}

/// Runs the built MSI's `InstallExecuteSequence` up to `InstallValidate` in a session opened
/// without installing, with every public directory set as `msiexec` would set it from the
/// command line, and reads where each directory resolves. WiX schedules `SetDirectory` after
/// `CostFinalize`, so the run goes past it.
#[cfg(windows)]
#[test]
#[ignore = "needs the built MSI; installer.yml sets SIMI_RELEASE_DIR"]
fn command_line_cannot_move_the_install() {
    use std::process::Command;

    let dir = std::env::var("SIMI_RELEASE_DIR").expect("SIMI_RELEASE_DIR names the release");
    let msi = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("msi"))
        })
        .unwrap_or_else(|| panic!("no MSI in {dir}"));
    let script = r#"
$ErrorActionPreference = 'Stop'
function Invoke-Com($target, $name, $flags, $arguments) {
  $target.GetType().InvokeMember($name, $flags, $null, $target, $arguments)
}
$installer = New-Object -ComObject WindowsInstaller.Installer
Invoke-Com $installer 'UILevel' 'SetProperty' @(2) | Out-Null
$session = Invoke-Com $installer 'OpenPackage' 'InvokeMethod' @($env:SIMI_MSI, 1)
foreach ($pair in @(@('INSTALLDIR', 'C:\simi-moved\'), @('VARDIR', 'C:\simi-moved\var\'), @('LOGSDIR', 'C:\simi-moved\logs\'))) {
  Invoke-Com $session 'Property' 'SetProperty' $pair | Out-Null
}
$database = Invoke-Com $session 'Database' 'GetProperty' $null
$view = Invoke-Com $database 'OpenView' 'InvokeMethod' @('SELECT `Action`, `Condition`, `Sequence` FROM `InstallExecuteSequence` ORDER BY `Sequence`')
Invoke-Com $view 'Execute' 'InvokeMethod' $null | Out-Null
while ($true) {
  $row = Invoke-Com $view 'Fetch' 'InvokeMethod' $null
  if ($null -eq $row) { throw 'the sequence has no InstallValidate' }
  $action = Invoke-Com $row 'StringData' 'GetProperty' @(1)
  if ($action -eq 'InstallValidate') { break }
  $condition = Invoke-Com $row 'StringData' 'GetProperty' @(2)
  if ([int](Invoke-Com $row 'StringData' 'GetProperty' @(3)) -le 0) { continue }
  if ($condition -and (Invoke-Com $session 'EvaluateCondition' 'InvokeMethod' @($condition)) -ne 1) { continue }
  $status = Invoke-Com $session 'DoAction' 'InvokeMethod' @($action)
  [Console]::Error.WriteLine("$action $status")
  if ($status -ne 0 -and $status -ne 1) { throw "$action returned $status" }
}
foreach ($id in @('INSTALLDIR', 'VARDIR', 'LOGSDIR')) {
  "$id=$(Invoke-Com $session 'TargetPath' 'GetProperty' @($id))"
}
"#;
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("SIMI_MSI", &msi)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let program_files = std::env::var("ProgramW6432").unwrap();
    let resolved = String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n");
    let expected = format!(
        "INSTALLDIR={program_files}\\Simi GCS\\\n\
         VARDIR={program_files}\\Simi GCS\\var\\\n\
         LOGSDIR={program_files}\\Simi GCS\\logs\\\n"
    );
    assert_eq!(
        resolved.to_lowercase(),
        expected.to_lowercase(),
        "actions run:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
