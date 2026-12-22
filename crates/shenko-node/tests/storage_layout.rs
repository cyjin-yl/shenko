use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use rusqlite::Connection;
use shenko_node::{Node, Request};
use shenko_types::ids::EntityId;

fn page_bytes(dir: &Path) -> u32 {
    Connection::open(dir.join("node.sqlite3")).unwrap()
        .query_row("PRAGMA page_size", [], |row| row.get(0)).unwrap()
}

/// A new database gets 16 KiB pages. Rebuilding one offline with another page
/// size keeps the installation, and opening it never changes that size.
#[test]
fn page_size_is_chosen_at_creation_and_survives_an_offline_rebuild() {
    let root = tempfile::tempdir().unwrap();
    let created = root.path().join("created");
    let mut node = Node::open(&created).unwrap();
    node.handle(Request::Initialize { node_id: EntityId::new(), identity: None }).unwrap();
    let status = node.role_status().unwrap();
    drop(node);
    assert_eq!(page_bytes(&created), 16 * 1024);

    let mut from = created;
    for size in [4096_u32, 16 * 1024] {
        let to = root.path().join(format!("rebuilt-{size}"));
        std::fs::create_dir(&to).unwrap();
        std::fs::set_permissions(&to, PermissionsExt::from_mode(0o700)).unwrap();
        let conn = Connection::open(from.join("node.sqlite3")).unwrap();
        conn.pragma_update(None, "page_size", size).unwrap();
        conn.execute("VACUUM INTO ?1", [to.join("node.sqlite3").to_str().unwrap()]).unwrap();
        drop(conn);
        assert_eq!(Node::open(&to).unwrap().role_status().unwrap(), status);
        assert_eq!(page_bytes(&to), size);
        from = to;
    }
}
