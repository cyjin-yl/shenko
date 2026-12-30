use rusqlite::Connection;
use shenko_node::{Node, Request};
use shenko_types::ids::EntityId;

/// A commit reads only its own slot's acknowledgements, in a new database and
/// in one upgraded from the schema that had no index for it.
#[test]
fn slot_acknowledgements_are_looked_up_by_index_after_an_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path().join("node");
    let mut node = Node::open(&dir).unwrap();
    node.handle(Request::Initialize { node_id: EntityId::new(), identity: None }).unwrap();
    let status = node.role_status().unwrap();
    drop(node);
    let open = || Connection::open(dir.join("node.sqlite3")).unwrap();
    let plan = || -> String {
        open().query_row(
            "EXPLAIN QUERY PLAN SELECT data FROM node_control_acknowledgements \
             WHERE idx=1 AND term=1 AND proposer='p'", [], |row| row.get(3)).unwrap()
    };
    assert!(plan().starts_with("SEARCH"), "{}", plan());

    open().execute_batch(
        "DROP INDEX node_control_acknowledgement_slot; DROP TABLE node_control_closures; ALTER TABLE objects DROP COLUMN compressed; PRAGMA user_version=10;").unwrap();
    assert!(plan().starts_with("SCAN"), "{}", plan());
    // A start recognizes its own older node, then takes it and upgrades it.
    assert!(Node::open_inspect(&dir).is_err());
    assert_eq!(Node::recorded_materialization_roots(&dir).unwrap(), Some(Vec::new()));
    assert!(plan().starts_with("SCAN"), "{}", plan());
    Node::upgrade_storage(&dir).unwrap();
    assert_eq!(Node::open_inspect(&dir).unwrap().unwrap().role_status().unwrap(), status);
    assert!(plan().starts_with("SEARCH"), "{}", plan());
}
