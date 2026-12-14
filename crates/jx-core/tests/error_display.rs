// Integration tests for the public error surface.

use jx_core::{ErrorKind, JxError};

#[test]
fn display_carries_machine_readable_kind() {
    let e = JxError::permission_denied("nope");
    assert_eq!(e.to_string(), "[permission_denied] nope");
    for kind in [
        ErrorKind::InvalidArgument,
        ErrorKind::ElementNotFound,
        ErrorKind::Protocol,
    ] {
        let json = serde_json::to_string(&kind).unwrap();
        let name = json.trim_matches('"');
        assert_eq!(kind.as_str(), name, "as_str matches the serde wire form");
    }
}
