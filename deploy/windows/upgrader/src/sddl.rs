//! Whether a directory's security descriptor, as `(Get-Acl).Sddl` prints it, lets only SYSTEM
//! and Administrators in. Read as SDDL, never as localized `icacls` text.

const ADMINS: [&str; 2] = ["BA", "S-1-5-32-544"];
const SYSTEM: [&str; 2] = ["SY", "S-1-5-18"];

fn trusted(sid: &str) -> bool {
    ADMINS.contains(&sid) || SYSTEM.contains(&sid)
}

/// The value of each top-level `O:`, `G:`, `D:` and `S:` section.
fn sections(sddl: &str) -> Vec<(char, &str)> {
    let bytes = sddl.as_bytes();
    let mut starts = Vec::new();
    let mut depth = 0usize;
    for (at, byte) in bytes.iter().enumerate() {
        match byte {
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b'O' | b'G' | b'D' | b'S'
                if depth == 0
                    && bytes.get(at + 1) == Some(&b':')
                    && (at == 0 || bytes[at - 1] != b'-') =>
            {
                starts.push(at);
            }
            _ => {}
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(index, start)| {
            let end = starts.get(index + 1).copied().unwrap_or(sddl.len());
            (char::from(bytes[*start]), &sddl[start + 2..end])
        })
        .collect()
}

/// Owned by Administrators or SYSTEM, with a protected DACL whose every allow entry names one
/// of them, and Administrators among them.
pub fn is_private(sddl: &str) -> bool {
    let sections = sections(sddl);
    let find = |name: char| {
        sections
            .iter()
            .find(|(section, _)| *section == name)
            .map(|(_, value)| *value)
    };
    let (Some(owner), Some(dacl)) = (find('O'), find('D')) else {
        return false;
    };
    if !trusted(owner) {
        return false;
    }
    let Some(open) = dacl.find('(') else {
        return false;
    };
    let (flags, aces) = dacl.split_at(open);
    if !flags.contains('P') || !aces.ends_with(')') {
        return false;
    }
    let mut admins = false;
    for ace in aces[1..aces.len() - 1].split(")(") {
        let fields: Vec<&str> = ace.split(';').collect();
        let (Some(kind), Some(sid)) = (fields.first(), fields.get(5)) else {
            return false;
        };
        match *kind {
            "A" if trusted(sid) => admins |= ADMINS.contains(sid),
            "D" => {}
            _ => return false,
        }
    }
    admins
}

#[cfg(test)]
mod tests {
    use super::is_private;

    #[test]
    fn only_system_and_administrators_pass() {
        assert!(is_private("O:BAG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"));
        assert!(is_private("O:SYG:SYD:PAI(A;OICI;FA;;;BA)(A;OICI;FA;;;SY)"));
        assert!(is_private(
            "O:S-1-5-32-544G:S-1-5-18D:PAI(A;OICI;FA;;;S-1-5-18)(A;OICI;FA;;;S-1-5-32-544)"
        ));
        let service = "S-1-5-80-1-2-3-4-5";
        for refused in [
            format!("O:BAG:SYD:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1301bf;;;{service})"),
            format!("O:{service}D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"),
            "O:BAG:SYD:AI(A;OICIID;FA;;;SY)(A;OICIID;FA;;;BA)".to_owned(),
            "O:BAG:SYD:PAI(A;OICI;FA;;;SY)".to_owned(),
            "O:BAG:SYD:NO_ACCESS_CONTROL".to_owned(),
            "O:BAG:SY".to_owned(),
            "O:BAG:SYD:PAI(OA;;FA;;;BA)".to_owned(),
            String::new(),
        ] {
            assert!(!is_private(&refused), "{refused}");
        }
    }
}
