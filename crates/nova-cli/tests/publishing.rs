use serde_json::{json, Value};
use std::process::Command;

#[test]
fn configure_publish_and_revoke_from_cli() {
    let profile = tempfile::tempdir().unwrap();
    let run = |args: &[&str], ok: bool| {
        let out = Command::new(env!("CARGO_BIN_EXE_nova-cli"))
            .env("NOVA_KEYSTORE", "0")
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/dev/null")
            .env("NOVA_DATA_DIR", profile.path())
            .args(["--no-lan", "--no-internet", "--bootstrap", "127.0.0.1:43897", "--wait", "0"])
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.success(), ok, "{args:?} {}", String::from_utf8_lossy(&out.stderr));
        if ok {
            serde_json::from_slice::<Value>(&out.stdout).unwrap()
        } else {
            Value::Null
        }
    };
    let a = run(&["keygen", "alice", "--unprotected"], true);
    let b = run(&["keygen", "bob", "--unprotected"], true);
    let index = run(&["create", "Collection"], true);
    let id = index["id"].as_str().unwrap();
    let policy = profile.path().join("policy.json");
    let file = policy.to_str().unwrap();
    let root = json!({"keys":[a["public_key"]],"required":1});
    let mut data = json!({"publish":{"keys":[a["public_key"],b["public_key"]],"required":2},"root":root,"mint":root,"revoke":root});
    std::fs::write(file, data.to_string()).unwrap();
    run(&["publish", id, "alice", "--policy", file], false);
    let v = run(&["publish", id, "alice", "--policy", file, "--also", "bob"], true);
    let status = run(&["publishing-keys", id], true);
    assert_eq!(status["policy"]["publish"]["required"], 2);
    assert_eq!(status["version"], v["index_id"]);
    data["publish"] = root;
    std::fs::write(file, data.to_string()).unwrap();
    run(&["publish", id, "alice", "--policy", file], false);
    let v2 = run(&["publish", id, "alice", "--policy", file, "--parent", v["id"].as_str().unwrap()], true);
    assert_eq!(v2["prev"], v["id"]);
    run(&["rename", id, "Collection 2"], true);
    run(&["publish", id, "bob"], false);
    let v3 = run(&["publish", id, "alice"], true);
    assert_eq!(v3["index_id"], v["index_id"]);
    assert_eq!(v3["seq"], 2);
    run(&["create", "Restricted", "--private", "--encrypted"], true);
    let listing = run(&["keys"], true);
    let keys = listing["keys"].as_array().unwrap();
    assert_eq!(keys.len(), 4);
    assert_eq!(keys[0]["public_key"], a["public_key"]);
    assert_eq!(keys[0]["algorithm"], "Ed25519");
    assert_eq!(keys[0]["indexes"], json!(["Collection 2"]));
    for key in &keys[2..] {
        assert!(key.get("public_key").is_none() && key.get("secret").is_none());
        assert!(key["algorithm"].is_string());
        assert_eq!(key["indexes"], json!(["Restricted"]));
    }
}
