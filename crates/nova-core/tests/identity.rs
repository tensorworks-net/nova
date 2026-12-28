use std::{
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};
use tensorworks_nova::{Nova, BITTORRENT, FORWARD};

fn connect(profile: &Path) -> Nova {
    let mut node = Nova::open(profile).unwrap();
    node.connect_with(tensorworks_nova::DiscoveryConfig { no_internet: true, ..Default::default() }, |_| {}).unwrap();
    node
}

fn wait_for(condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "Timed out waiting for a signed identity");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn persistent_by_default_and_rotation_is_independent_of_publishing() {
    let dir = tempfile::tempdir().unwrap();
    let node = Nova::open(dir.path()).unwrap();
    assert!(node.peer_id().is_none());
    let identity = node.peer_identity().unwrap();
    assert_eq!(identity.peer_id.len(), 64);
    assert!(!identity.new_id_on_start);
    let publisher = node.generate_key("publisher", None).unwrap();
    let index = node.create_index("Preserved").unwrap();
    let published = node.publish(&index.id, "publisher", None).unwrap();
    node.set_option(BITTORRENT, FORWARD, false).unwrap();
    let a = connect(dir.path());
    let id = a.peer_id().unwrap();
    assert_eq!(identity.peer_id, id);
    drop(a);
    let b = connect(dir.path());
    assert_eq!(b.peer_id().unwrap(), id);
    let next = b.regenerate_peer_id().unwrap();
    assert_ne!(id, next.peer_id);
    assert_eq!(b.peer_id().unwrap(), next.peer_id);
    drop(b);
    assert_eq!(connect(dir.path()).peer_id().unwrap(), next.peer_id);
    node.set_new_peer_id_on_start(true).unwrap();
    assert_eq!(node.keys().unwrap()[0].public_key, publisher.public_key);
    assert_eq!(node.indexes().unwrap()[0].published.as_ref().unwrap().id, published.id);
    assert!(!node.extensions().unwrap()[0].options[0].value);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(fs::metadata(dir.path().join("peer.key")).unwrap().permissions().mode() & 0o077, 0);
    }
}

#[test]
fn concurrent_clients_share_a_session_and_other_profiles_observe_rotation() {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let offline = Nova::open(dir.path()).unwrap();
    let before = offline.set_new_peer_id_on_start(true).unwrap().peer_id;
    assert_eq!(offline.peer_identity().unwrap().peer_id, before);
    let a = connect(dir.path());
    let first = a.peer_id().unwrap();
    assert_ne!(first, before);
    let b = connect(dir.path());
    assert_eq!(first, b.peer_id().unwrap());
    let observer = connect(other.path());
    assert_ne!(first, observer.peer_id().unwrap());
    let count = |id: &str| observer.peers().iter().filter(|peer| peer.id == id).count();
    wait_for(|| count(&first) == 1);
    assert!(!a.peers().iter().any(|p| p.id == first));
    let changed = a.regenerate_peer_id().unwrap();
    assert_ne!(changed.peer_id, first);
    assert!(changed.new_id_on_start);
    wait_for(|| b.peer_id().unwrap() == changed.peer_id && count(&changed.peer_id) == 1 && count(&first) == 0);
    let external = offline.regenerate_peer_id().unwrap();
    wait_for(|| a.peer_id().unwrap() == external.peer_id && count(&external.peer_id) == 1);
    drop(a);
    drop(b);
    let restarted = connect(dir.path());
    let latest = restarted.peer_id().unwrap();
    assert_ne!(latest, external.peer_id);
    restarted.set_new_peer_id_on_start(false).unwrap();
    drop(restarted);
    assert_eq!(connect(dir.path()).peer_id().unwrap(), latest);
}

#[test]
fn damaged_key_requires_explicit_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let mut node = Nova::open(dir.path()).unwrap();
    let key = dir.path().join("peer.key");
    fs::write(&key, b"truncated").unwrap();
    assert!(node.peer_identity().is_err());
    assert!(node
        .connect_with(tensorworks_nova::DiscoveryConfig { no_internet: true, ..Default::default() }, |_| {})
        .is_err());
    assert_eq!(fs::read(&key).unwrap(), b"truncated");
    let new_id = node.regenerate_peer_id().unwrap().peer_id;
    node.connect_with(tensorworks_nova::DiscoveryConfig { no_internet: true, ..Default::default() }, |_| {}).unwrap();
    assert_eq!(new_id, node.peer_id().unwrap());
}
