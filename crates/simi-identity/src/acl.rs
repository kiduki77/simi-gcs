//! The key file's Windows DACL. A file inherits its directory's ACL, and under `C:\ProgramData` that
//! lets every local user read it.

use std::io;
use std::path::Path;

use windows_permissions::constants::{
    AccessRights, AceFlags, AceType, SeObjectType, SecurityInformation,
};
use windows_permissions::utilities::current_process_sid;
use windows_permissions::wrappers::{GetNamedSecurityInfo, SetNamedSecurityInfo};
use windows_permissions::{LocalBox, SecurityDescriptor};

const FILE_READ_DATA: AccessRights = AccessRights::Bit0;

/// Groups that hold every local account, by string SID.
const BROAD_GROUPS: [(&str, &str); 3] = [
    ("S-1-1-0", "Everyone"),
    ("S-1-5-11", "Authenticated Users"),
    ("S-1-5-32-545", "Users"),
];

/// Replaces the DACL of `path` with full control for the account running this process, SYSTEM, and
/// Administrators, and turns inheritance off.
pub(crate) fn restrict_to_owner(path: &Path) -> io::Result<()> {
    let account = current_process_sid()?;
    let descriptor: LocalBox<SecurityDescriptor> =
        format!("D:P(A;;FA;;;{account})(A;;FA;;;SY)(A;;FA;;;BA)").parse()?;
    let dacl = descriptor
        .dacl()
        .ok_or_else(|| io::Error::other("the SDDL holds no DACL"))?;
    SetNamedSecurityInfo(
        path.as_os_str(),
        SeObjectType::SE_FILE_OBJECT,
        SecurityInformation::Dacl | SecurityInformation::ProtectedDacl,
        None,
        None,
        Some(dacl),
        None,
    )
}

/// The first group of every local account that may read `path`, if any. A missing DACL lets everyone
/// in.
pub(crate) fn readable_by_everyone(path: &Path) -> io::Result<Option<&'static str>> {
    let descriptor = GetNamedSecurityInfo(
        path.as_os_str(),
        SeObjectType::SE_FILE_OBJECT,
        SecurityInformation::Dacl,
    )?;
    let Some(dacl) = descriptor.dacl() else {
        return Ok(Some("Everyone"));
    };
    let read = FILE_READ_DATA | AccessRights::GenericRead | AccessRights::GenericAll;
    for ace in (0..dacl.len()).filter_map(|index| dacl.get_ace(index)) {
        if ace.ace_type() != AceType::ACCESS_ALLOWED_ACE_TYPE
            || ace.flags().contains(AceFlags::InheritOnly)
            || !ace.mask().intersects(read)
        {
            continue;
        }
        let Some(sid) = ace.sid().map(ToString::to_string) else {
            continue;
        };
        if let Some((_, group)) = BROAD_GROUPS.iter().find(|(known, _)| *known == sid) {
            return Ok(Some(group));
        }
    }
    Ok(None)
}
