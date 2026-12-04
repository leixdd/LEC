//! Renders the Account and Settings scenes headless with the real binary and checks the layout:
//! no scroll viewport collapses to 0 pt, and the dialog's controls are drawn inside it, inside
//! the window, and can be pressed. Scenes use an in-memory database and a temp HOME.

use std::process::Command;

use serde_json::Value;

/// Renders `scene` at `w`×`h` and returns the tree and stderr.
fn render(scene: &str, w: u32, h: u32) -> (Value, String) {
    let dir = std::env::temp_dir().join(format!("lec-scene-layout-{scene}-{w}x{h}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let tree = dir.join("tree.json");
    let out = Command::new(env!("CARGO_BIN_EXE_local-email-client"))
        .args(["--scene", scene, "--size", &format!("{w}x{h}"), "--settle", "--tree"])
        .arg(&tree)
        .env("HOME", &dir)
        .env_remove("LOCAL_EMAIL_CLIENT_DB")
        .env_remove("LOCAL_EMAIL_CLIENT_CONFIG")
        .output()
        .expect("run the app headless");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{scene} failed: {stderr}");
    let v = serde_json::from_slice(&std::fs::read(&tree).unwrap()).unwrap();
    std::fs::remove_dir_all(&dir).ok();
    (v, stderr)
}

fn find<'a>(n: &'a Value, key: &str) -> Option<&'a Value> {
    if n.get("key").and_then(Value::as_str) == Some(key) {
        return Some(n);
    }
    let kids = n.as_object()?.values().flat_map(|v| match v {
        Value::Array(a) => a.iter().collect::<Vec<_>>(),
        Value::Object(_) => vec![v],
        _ => vec![],
    });
    kids.into_iter().find_map(|c| find(c, key))
}

fn rect(n: &Value) -> [f64; 4] {
    let b: Vec<f64> = n["bounds"].as_array().unwrap().iter().map(|x| x.as_f64().unwrap()).collect();
    [b[0], b[1], b[2], b[3]]
}

fn inside(inner: [f64; 4], outer: [f64; 4]) -> bool {
    inner[0] >= outer[0] - 0.5 && inner[1] >= outer[1] - 0.5 && inner[0] + inner[2] <= outer[0] + outer[2] + 0.5 && inner[1] + inner[3] <= outer[1] + outer[3] + 0.5
}

/// `keys` must be drawn inside the dialog and pressable: in the header, the footer, or the
/// part of the scrolling body in view.
fn check(scene: &str, w: u32, h: u32, keys: &[&str]) {
    check_in(scene, "account-settings-dialog", w, h, keys);
}

fn check_in(scene: &str, dialog: &str, w: u32, h: u32, keys: &[&str]) {
    let (tree, stderr) = render(scene, w, h);
    assert!(!stderr.contains("0 pt tall"), "{scene} at {w}x{h}: a scroll viewport collapsed:\n{stderr}");
    let d = rect(find(&tree, dialog).unwrap_or_else(|| panic!("{scene}: no {dialog}")));
    assert!(d[3] > 200.0, "{scene} at {w}x{h}: the dialog is only {} pt tall", d[3]);
    assert!(inside(d, [0.0, 0.0, w as f64, h as f64]), "{scene} at {w}x{h}: dialog {d:?} is outside the window");
    for key in keys {
        let n = find(&tree, key).unwrap_or_else(|| panic!("{scene}: no {key}"));
        let r = rect(n);
        assert!(r[2] > 0.0 && r[3] > 0.0 && inside(r, d), "{scene} at {w}x{h}: {key} {r:?} is not inside the dialog {d:?}");
        let actions: Vec<&str> = n["actions"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        assert!(actions.contains(&"click") || actions.contains(&"focus"), "{scene}: {key} cannot be pressed: {actions:?}");
    }
}

#[test]
fn account_settings_dialog_fits_its_content_and_the_window() {
    // The default window: everything named is in view.
    check("account-settings", 1280, 800, &["btn-account-edit", "btn-settings-close", "btn-account-remove"]);
    check_in("remove-account", "remove-dialog", 1280, 800, &["remove-delete-files", "btn-remove-cancel", "btn-remove-confirm"]);
    let (tree, _) = render("remove-account", 1280, 800);
    let states = |key: &str| find(&tree, key).and_then(|n| n["states"].as_array()).map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect::<Vec<_>>()).unwrap_or_default();
    assert!(states("btn-remove-cancel").iter().any(|s| s == "focused"), "Cancel has the initial focus");
    assert!(states("remove-delete-files").iter().any(|s| s == "unchecked"), "deleting files is off by default");
    check("account-edit", 1280, 800, &["acct-name", "acct-port", "acct-smtp-port", "btn-account-save", "btn-account-cancel", "btn-settings-close"]);
    // Shorter windows: the body scrolls, the dialog still fits, and header and footer stay in view.
    for (w, h) in [(1280, 600), (900, 480)] {
        check("account-settings", w, h, &["btn-settings-close"]);
        check("account-edit", w, h, &["acct-name", "btn-account-save", "btn-account-cancel", "btn-settings-close"]);
    }
}

#[test]
fn settings_mcp_section_is_inside_the_window() {
    // The app Settings modal on the MCP section (MCP on, account 1 ticked): the section tabs, the
    // switch, the account tick and the copy button are drawn inside the dialog and can be pressed.
    check_in(
        "settings-mcp",
        "settings-dialog",
        1280,
        800,
        &["settings-nav-storage", "settings-nav-accounts", "settings-nav-mcp", "mcp-enabled", "mcp-account-1", "btn-mcp-copy"],
    );
    // The config block scrolls, so only its top edge must be in the dialog.
    let (tree, stderr) = render("settings-mcp", 1280, 800);
    assert!(!stderr.contains("0 pt tall"), "a scroll viewport collapsed:\n{stderr}");
    let d = rect(find(&tree, "settings-dialog").expect("no settings-dialog"));
    let config = rect(find(&tree, "mcp-config").expect("no mcp-config"));
    assert!(config[2] > 0.0 && config[3] > 0.0, "mcp-config has no size: {config:?}");
    assert!(config[1] >= d[1] && config[1] < d[1] + d[3], "mcp-config starts outside the dialog {d:?}: {config:?}");
    // The AGENT PROMPT section below it: the copy button sits inside the dialog's width and the
    // prompt block is drawn (it may sit below the fold, where the page scrolls to it).
    let btn_node = find(&tree, "btn-mcp-copy-prompt").expect("no btn-mcp-copy-prompt");
    assert!(btn_node["actions"].as_array().is_some_and(|a| a.iter().any(|x| x == "click")), "btn-mcp-copy-prompt cannot be pressed");
    let btn = rect(btn_node);
    assert!(btn[2] > 0.0 && btn[3] > 0.0 && btn[0] >= d[0] && btn[0] + btn[2] <= d[0] + d[2], "btn-mcp-copy-prompt {btn:?} is not inside the dialog {d:?}");
    let prompt = rect(find(&tree, "mcp-prompt").expect("no mcp-prompt"));
    assert!(prompt[2] > 0.0 && prompt[3] > 0.0 && prompt[1] > config[1], "mcp-prompt {prompt:?} is not drawn below mcp-config {config:?}");
}
