//! The Windows MSI (`wix/main.wxs`) installs the agent under
//! `%ProgramData%\Amazon\CodeDeploy` and gives that install root an explicit
//! Administrators-only ACL (Windows Installer adds LocalSystem itself) instead
//! of the permissions it would otherwise inherit from `%ProgramData%`.
//!
//! The model is the one the 1.x MSI shipped with: an Administrators Permission
//! on the install root, which every subfolder inherits. For an existing tree,
//! `bin` carries the same Permission, `RestampInstallTreeAcl` re-derives the
//! inherited ACEs under the root, and `ResetInstallRootOwner` and
//! `ResetBinDirOwner` make Administrators the owner of both folders, since an
//! owner can always rewrite the ACL. The MSI is not built by this crate, so this
//! test reads the WiX source and fails the build if any of that is removed or
//! loosened.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Directory `Id` of the install root in `wix/main.wxs`.
const INSTALL_ROOT: &str = "INSTALLDIR";
/// Directory `Id` of the service binary's folder in `wix/main.wxs`.
const BIN: &str = "BinDir";
/// The only grantee allowed in the package (LocalSystem is implicit).
const ADMINISTRATORS: &str = "Administrators";
/// Action that re-derives the inherited ACEs under the install root.
const RESTAMP_ACTION: &str = "RestampInstallTreeAcl";
/// Actions that make Administrators the owner of the install root and of bin,
/// with the folder each one targets and the path it passes to icacls.
const OWNER_ACTIONS: [(&str, &str, &str); 2] = [
    ("ResetInstallRootOwner", INSTALL_ROOT, "&quot;[INSTALLDIR].&quot;"),
    ("ResetBinDirOwner", BIN, "&quot;[BinDir].&quot;"),
];
/// `BUILTIN\Administrators` and `NT AUTHORITY\SYSTEM`: the only SIDs the
/// restamp may grant. Spelled as SIDs in the package so the grant does not
/// depend on the host's language.
const ADMINISTRATORS_SID: &str = "*S-1-5-32-544";
const SYSTEM_SID: &str = "*S-1-5-18";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagKind {
    Open,
    Close,
    SelfClosing,
}

#[derive(Debug)]
struct Tag {
    name: String,
    attrs: BTreeMap<String, String>,
    kind: TagKind,
    /// Text between this tag and the next one, trimmed. Carries a WiX v3
    /// condition, which is element text rather than an attribute.
    text: String,
}

/// Minimal tag scanner for the WiX source: skips comments and processing
/// instructions, and ignores `>` inside quoted attribute values. Enough for
/// `main.wxs`, which uses no CDATA or entities in the elements checked here.
fn scan_tags(xml: &str) -> Vec<Tag> {
    let mut tags = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find('<') {
        rest = &rest[start..];
        let skip_to = |end: &str, rest: &str| rest.find(end).map_or(rest.len(), |i| i + end.len());
        if rest.starts_with("<!--") {
            rest = &rest[skip_to("-->", rest)..];
            continue;
        }
        if rest.starts_with("<?") {
            rest = &rest[skip_to("?>", rest)..];
            continue;
        }
        let mut in_quote = false;
        let end = rest
            .char_indices()
            .find(|&(_, c)| {
                if c == '"' {
                    in_quote = !in_quote;
                }
                c == '>' && !in_quote
            })
            .map_or(rest.len(), |(i, _)| i);
        let mut tag = parse_tag(&rest[1..end]);
        rest = &rest[(end + 1).min(rest.len())..];
        tag.text = rest[..rest.find('<').unwrap_or(rest.len())].trim().to_string();
        tags.push(tag);
    }
    tags
}

fn parse_tag(inner: &str) -> Tag {
    let (kind, body) = if let Some(body) = inner.strip_prefix('/') {
        (TagKind::Close, body)
    } else if let Some(body) = inner.strip_suffix('/') {
        (TagKind::SelfClosing, body)
    } else {
        (TagKind::Open, inner)
    };
    let body = body.trim();
    let name_end = body.find(char::is_whitespace).unwrap_or(body.len());
    let mut attrs = BTreeMap::new();
    let mut rest = &body[name_end..];
    while let Some(eq) = rest.find('=') {
        let key = rest[..eq].trim().to_string();
        let after = &rest[eq + 1..];
        let Some(open) = after.find('"') else { break };
        let Some(len) = after[open + 1..].find('"') else {
            break;
        };
        attrs.insert(key, after[open + 1..open + 1 + len].to_string());
        rest = &after[open + 1 + len + 1..];
    }
    Tag { name: body[..name_end].to_string(), attrs, kind, text: String::new() }
}

/// What the ACL checks need from the package.
#[derive(Debug, Default)]
struct Package {
    /// Folder Id → (component Id, Permission attributes) for each
    /// `CreateFolder/Permission`.
    folder_permissions: Vec<(String, String, BTreeMap<String, String>)>,
    /// `User` of every `Permission`/`PermissionEx`, wherever it appears.
    grantees: Vec<String>,
    /// Ids referenced by `ComponentRef`.
    component_refs: BTreeSet<String>,
    /// Attributes of every `CustomAction`, by `Id`.
    custom_actions: BTreeMap<String, BTreeMap<String, String>>,
    /// `Custom` entries of `InstallExecuteSequence`: action Id → (attributes,
    /// condition text).
    sequenced: BTreeMap<String, (BTreeMap<String, String>, String)>,
}

fn attr<'a>(tag: &'a Tag, key: &str) -> Option<&'a str> {
    tag.attrs.get(key).map(String::as_str)
}

fn analyze(xml: &str) -> Package {
    let mut pkg = Package::default();
    let mut stack: Vec<Tag> = Vec::new();
    for tag in scan_tags(xml) {
        if tag.kind == TagKind::Close {
            stack.pop();
            continue;
        }
        let nearest = |name: &str| stack.iter().rev().find(|t| t.name == name);
        // WiX resolves a folder from an explicit Directory attribute, then the
        // component's Directory, then the enclosing <Directory>.
        let folder = |own: Option<&str>| {
            own.or_else(|| nearest("Component").and_then(|c| attr(c, "Directory")))
                .or_else(|| nearest("Directory").and_then(|d| attr(d, "Id")))
                .unwrap_or_default()
                .to_string()
        };
        match tag.name.as_str() {
            "Permission" | "PermissionEx" => {
                pkg.grantees.push(attr(&tag, "User").unwrap_or_default().to_string());
                if let Some(create) = stack.last().filter(|t| t.name == "CreateFolder") {
                    let component = nearest("Component")
                        .and_then(|c| attr(c, "Id"))
                        .unwrap_or_default()
                        .to_string();
                    pkg.folder_permissions.push((
                        folder(attr(create, "Directory")),
                        component,
                        tag.attrs.clone(),
                    ));
                }
            },
            "ComponentRef" => {
                pkg.component_refs.insert(attr(&tag, "Id").unwrap_or_default().to_string());
            },
            "CustomAction" => {
                pkg.custom_actions
                    .insert(attr(&tag, "Id").unwrap_or_default().to_string(), tag.attrs.clone());
            },
            "Custom" if nearest("InstallExecuteSequence").is_some() => {
                pkg.sequenced.insert(
                    attr(&tag, "Action").unwrap_or_default().to_string(),
                    (tag.attrs.clone(), tag.text.clone()),
                );
            },
            _ => {},
        }
        if tag.kind == TagKind::Open {
            stack.push(tag);
        }
    }
    pkg
}

fn main_wxs() -> Package {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("wix/main.wxs");
    let xml = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
    analyze(&xml)
}

/// Folders that get an Administrators/GenericAll descriptor from a component
/// the feature actually installs.
fn locked_folders(pkg: &Package) -> BTreeSet<String> {
    pkg.folder_permissions
        .iter()
        .filter(|(_, component, attrs)| {
            pkg.component_refs.contains(component)
                && attrs.get("User").map(String::as_str) == Some(ADMINISTRATORS)
                && attrs.get("GenericAll").map(String::as_str) == Some("yes")
        })
        .map(|(folder, _, _)| folder.clone())
        .collect()
}

#[test]
fn only_install_root_and_bin_are_locked_to_administrators() {
    // Arrange
    let pkg = main_wxs();

    // Act
    let locked = locked_folders(&pkg);

    // Assert
    assert_eq!(
        locked,
        BTreeSet::from([INSTALL_ROOT.to_string(), BIN.to_string()]),
        "expected an installed CreateFolder/Permission User=\"{ADMINISTRATORS}\" \
         GenericAll=\"yes\" on {INSTALL_ROOT} and on {BIN}, and on no other folder"
    );
}

#[test]
fn package_declares_no_other_permissions() {
    // Arrange
    let pkg = main_wxs();

    // Act
    let count = pkg.grantees.len();

    // Assert
    assert_eq!(
        count, 2,
        "wix/main.wxs must declare exactly two Permissions (on {INSTALL_ROOT} and {BIN})"
    );
}

/// Every principal the restamp command names in an `icacls` grant, by SID
/// (`*S-…`) or by name: any `principal:perm` argument. Flags start with `/`,
/// and the executable and target are quoted (`&quot;…`).
fn restamp_grantees(command: &str) -> BTreeSet<String> {
    command
        .split_whitespace()
        .filter(|token| !token.starts_with('/') && !token.starts_with('&') && token.contains(':'))
        .map(|token| token.split(':').next().unwrap_or_default().to_string())
        .collect()
}

#[test]
fn install_tree_acl_is_restamped_from_the_root() {
    // Arrange
    let pkg = main_wxs();

    // Act
    let action = pkg.custom_actions.get(RESTAMP_ACTION);

    // Assert
    let action = action.unwrap_or_else(|| panic!("wix/main.wxs must declare {RESTAMP_ACTION}"));
    let get = |key: &str| action.get(key).map(String::as_str).unwrap_or_default();
    assert_eq!(get("Directory"), INSTALL_ROOT, "{RESTAMP_ACTION} must target {INSTALL_ROOT}");
    // Deferred and not impersonated: the ACL change runs as LocalSystem.
    assert_eq!(get("Execute"), "deferred", "{RESTAMP_ACTION} must be deferred");
    assert_eq!(get("Impersonate"), "no", "{RESTAMP_ACTION} must not impersonate");
    // Fail the install rather than leave the tree on its old ACL.
    assert_eq!(get("Return"), "check", "{RESTAMP_ACTION} must fail the install on error");

    let command = get("ExeCommand");
    for expected in ["icacls.exe", "[INSTALLDIR]", "/inheritance:r", "/grant:r"] {
        assert!(command.contains(expected), "{RESTAMP_ACTION} command must use {expected}");
    }
    assert_eq!(
        restamp_grantees(command),
        BTreeSet::from([ADMINISTRATORS_SID.to_string(), SYSTEM_SID.to_string()]),
        "{RESTAMP_ACTION} must grant {ADMINISTRATORS_SID} and {SYSTEM_SID} and nothing else"
    );
    // Both overwrite the explicit ACEs the agent grants its own directories.
    let upper = command.to_ascii_uppercase();
    for rejected in ["/T", "/RESET"] {
        assert!(!upper.contains(rejected), "{RESTAMP_ACTION} must not use {rejected}");
    }
}

#[test]
fn restamp_runs_after_the_files_are_installed_and_not_on_uninstall() {
    // Arrange
    let pkg = main_wxs();

    // Act
    let entry = pkg.sequenced.get(RESTAMP_ACTION);

    // Assert
    let (attrs, condition) = entry
        .unwrap_or_else(|| panic!("{RESTAMP_ACTION} must be sequenced in InstallExecuteSequence"));
    assert_eq!(
        attrs.get("After").map(String::as_str),
        Some("DuplicateFiles"),
        "{RESTAMP_ACTION} must run after DuplicateFiles, before the service is registered"
    );
    assert_eq!(condition, "NOT REMOVE", "{RESTAMP_ACTION} must be skipped on uninstall");
}

#[test]
fn no_permission_grants_access_beyond_administrators() {
    // Arrange
    let pkg = main_wxs();

    // Act
    let others: Vec<_> = pkg.grantees.iter().filter(|u| *u != ADMINISTRATORS).collect();

    // Assert
    assert!(others.is_empty(), "unexpected grantees in wix/main.wxs: {others:?}");
}

#[test]
fn locked_folders_are_owned_by_administrators() {
    // Arrange
    let pkg = main_wxs();

    for (id, folder, target) in OWNER_ACTIONS {
        // Act
        let action = pkg.custom_actions.get(id);

        // Assert
        let action = action.unwrap_or_else(|| panic!("wix/main.wxs must declare {id}"));
        let get = |key: &str| action.get(key).map(String::as_str).unwrap_or_default();
        assert_eq!(get("Directory"), folder, "{id} must target {folder}");
        // Deferred and not impersonated: the owner change runs as LocalSystem.
        assert_eq!(get("Execute"), "deferred", "{id} must be deferred");
        assert_eq!(get("Impersonate"), "no", "{id} must not impersonate");
        // Fail the install rather than leave a folder with its old owner.
        assert_eq!(get("Return"), "check", "{id} must fail the install on error");

        let command = get("ExeCommand");
        let expected = format!("icacls.exe&quot; {target} /setowner {ADMINISTRATORS_SID}");
        // The exact tail pins one name per call (icacls takes one) and an
        // owner of Administrators, not SYSTEM or a user.
        assert!(command.ends_with(&expected), "{id} command must end with {expected}: {command}");
        // icacls /T follows a junction when it recurses.
        assert!(!command.to_ascii_uppercase().contains("/T"), "{id} must not use /T");
    }
}

#[test]
fn owner_reset_runs_after_the_acl_restamp_and_not_on_uninstall() {
    // Arrange
    let pkg = main_wxs();
    let mut previous = RESTAMP_ACTION;

    for (id, _, _) in OWNER_ACTIONS {
        // Act
        let entry = pkg.sequenced.get(id);

        // Assert
        let (attrs, condition) =
            entry.unwrap_or_else(|| panic!("{id} must be sequenced in InstallExecuteSequence"));
        assert_eq!(
            attrs.get("After").map(String::as_str),
            Some(previous),
            "{id} must run after {previous}, once the DACL is back to Administrators and SYSTEM"
        );
        assert_eq!(condition, "NOT REMOVE", "{id} must be skipped on uninstall");
        previous = id;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanner_ignores_tags_inside_comments() {
        let xml = r#"<Wix><!-- <Permission User="Everyone" /> --><Feature Id="F" /></Wix>"#;
        assert!(analyze(xml).grantees.is_empty());
    }

    #[test]
    fn scanner_ignores_angle_bracket_in_attribute_value() {
        let tags = scan_tags(r#"<Product Description="a > b" Id="P" />"#);
        assert_eq!(tags[0].attrs.get("Id").map(String::as_str), Some("P"));
    }

    #[test]
    fn create_folder_directory_attribute_overrides_enclosing_directory() {
        let xml = r#"<Directory Id="A"><Component Id="C"><CreateFolder Directory="B">
                     <Permission User="Administrators" GenericAll="yes" />
                     </CreateFolder></Component></Directory><ComponentRef Id="C" />"#;
        assert_eq!(locked_folders(&analyze(xml)), BTreeSet::from(["B".to_string()]));
    }

    #[test]
    fn scanner_captures_element_text_as_a_condition() {
        let xml = r#"<InstallExecuteSequence><Custom Action="A" After="B">NOT REMOVE</Custom>
                     </InstallExecuteSequence>"#;
        let pkg = analyze(xml);
        assert_eq!(pkg.sequenced.get("A").map(|(_, c)| c.as_str()), Some("NOT REMOVE"));
    }

    #[test]
    fn custom_outside_the_execute_sequence_is_not_collected() {
        let xml =
            r#"<InstallUISequence><Custom Action="A" After="B">1</Custom></InstallUISequence>"#;
        assert!(analyze(xml).sequenced.is_empty());
    }

    #[test]
    fn grantees_include_principals_granted_by_name() {
        let command = "&quot;icacls.exe&quot; &quot;[INSTALLDIR].&quot; /inheritance:r /grant:r \
                       *S-1-5-32-544:(OI)(CI)F Users:(OI)(CI)F *S-1-5-18:F";
        assert_eq!(
            restamp_grantees(command),
            BTreeSet::from([
                "*S-1-5-32-544".to_string(),
                "Users".to_string(),
                "*S-1-5-18".to_string()
            ])
        );
    }

    #[test]
    fn permission_in_unreferenced_component_does_not_lock_folder() {
        let xml = r#"<Directory Id="A"><Component Id="C"><CreateFolder>
                     <Permission User="Administrators" GenericAll="yes" />
                     </CreateFolder></Component></Directory>"#;
        assert!(locked_folders(&analyze(xml)).is_empty());
    }
}
