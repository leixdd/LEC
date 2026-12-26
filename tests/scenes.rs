//! Renders the Account and Settings scenes headless with the real binary and checks the layout:
//! no scroll viewport collapses to 0 pt, and the dialog's controls are drawn inside it, inside
//! the window, and can be pressed. Scenes use an in-memory database and a temp HOME (and temp
//! TMP, TEMP, LOCALAPPDATA and APPDATA on Windows).

use std::process::Command;

use serde_json::Value;

/// A fresh temp folder for one render. Tests run in parallel and may render the same scene at
/// the same size: a per-call counter keeps them from sharing (and deleting) each other's files.
fn render_dir(kind: &str, scene: &str, w: u32, h: u32) -> std::path::PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    std::env::temp_dir().join(format!("lec-scene-{kind}-{scene}-{w}x{h}-{}-{n}", std::process::id()))
}

/// Renders `scene` at `w`×`h` and returns the tree and stderr.
fn render(scene: &str, w: u32, h: u32) -> (Value, String) {
    let dir = render_dir("layout", scene, w, h);
    std::fs::create_dir_all(&dir).unwrap();
    let tree = dir.join("tree.json");
    let out = Command::new(env!("CARGO_BIN_EXE_local-email-client"))
        .args(["--scene", scene, "--size", &format!("{w}x{h}"), "--settle", "--tree"])
        .arg(&tree)
        .env("HOME", &dir)
        // The redesign scene refills a fixed temp folder: each render gets its own, so renders
        // running in parallel never delete each other's demo files.
        .env("TMPDIR", &dir)
        // Windows: its temp folder (TMP, then TEMP) and app data folders, never the real ones.
        .env("TMP", &dir)
        .env("TEMP", &dir)
        .env("LOCALAPPDATA", &dir)
        .env("APPDATA", &dir)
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

/// The accessible name and states of the node keyed `key`.
fn name_states(tree: &Value, key: &str) -> (String, Vec<String>) {
    let n = find(tree, key).unwrap_or_else(|| panic!("no {key}"));
    let name = n["name"].as_str().unwrap_or_default().to_string();
    let states = n["states"].as_array().map(|a| a.iter().filter_map(Value::as_str).map(String::from).collect()).unwrap_or_default();
    (name, states)
}

#[test]
fn settings_language_section_fits_and_headless_system_is_english() {
    let keys = ["settings-nav-storage", "settings-nav-accounts", "settings-nav-language", "settings-nav-mcp", "language-system", "language-en", "language-ja"];
    check_in("settings-language", "settings-dialog", 1280, 800, &keys);
    check_in("ja-settings-language", "settings-dialog", 1280, 800, &keys);
    // Headless, System never follows the machine's language: it reads English.
    let (tree, _) = render("settings-language", 1280, 800);
    let (name, states) = name_states(&tree, "language-system");
    assert_eq!(name, "System (English)");
    assert!(states.iter().any(|s| s == "checked"), "System is the default: {states:?}");
    assert_eq!(name_states(&tree, "settings-nav-language").0, "Language");
    // Japanese chosen: the whole dialog is Japanese, and 日本語 is checked.
    let (tree, _) = render("ja-settings-language", 1280, 800);
    assert_eq!(name_states(&tree, "settings-nav-language").0, "言語");
    assert_eq!(name_states(&tree, "settings-dialog").0, "設定");
    assert_eq!(name_states(&tree, "language-system").0, "システム（English）");
    assert!(name_states(&tree, "language-ja").1.iter().any(|s| s == "checked"));
}

#[test]
fn japanese_dialogs_fit_like_the_english_ones() {
    check("ja-account-settings", 1280, 800, &["btn-account-edit", "btn-settings-close", "btn-account-remove"]);
    check_in("ja-remove-account", "remove-dialog", 1280, 800, &["remove-delete-files", "btn-remove-cancel", "btn-remove-confirm"]);
    check("ja-account-edit", 1280, 800, &["acct-name", "acct-port", "acct-smtp-port", "btn-account-save", "btn-account-cancel", "btn-settings-close"]);
    for (w, h) in [(1280, 600), (900, 480)] {
        check("ja-account-settings", w, h, &["btn-settings-close"]);
        check("ja-account-edit", w, h, &["acct-name", "btn-account-save", "btn-account-cancel", "btn-settings-close"]);
    }
    for scene in ["add-dialog-tiles", "ja-add-dialog-tiles"] {
        check_in(scene, "add-dialog", 1280, 800, &["tile-google", "tile-pop", "tile-imap", "btn-dialog-close"]);
    }
    for scene in ["add-dialog-pop", "ja-add-dialog-pop"] {
        check_in(scene, "add-dialog", 1280, 800, &["btn-back", "field-display-name", "field-email", "field-port", "field-smtp-port", "field-folder", "btn-add-account"]);
    }
    check_in("ja-settings-mcp", "settings-dialog", 1280, 800, &["settings-nav-mcp", "mcp-enabled", "mcp-account-1", "btn-mcp-copy"]);
    check_in("ja-compose", "compose-dialog", 1280, 800, &["compose-to", "compose-subject", "compose-body", "compose-send"]);
    let (tree, _) = render("ja-remove-account", 1280, 800);
    assert_eq!(name_states(&tree, "btn-remove-cancel").0, "キャンセル");
    assert_eq!(name_states(&tree, "btn-remove-confirm").0, "アカウントを削除");
}

/// The window sizes the Add account dialog must fit: the default, shorter windows a tiling
/// window manager gives, and the minimum.
const ADD_SIZES: [(u32, u32); 4] = [(1280, 800), (1280, 600), (900, 480), (640, 480)];

#[test]
fn add_dialog_fits_the_window_with_its_header_and_footer_in_view() {
    for (w, h) in ADD_SIZES {
        for scene in ["add-dialog-tiles", "ja-add-dialog-tiles"] {
            check_in(scene, "add-dialog", w, h, &["btn-dialog-close", "tile-google", "tile-pop", "tile-imap"]);
        }
        // The forms: the close button and Add account stay in view, the body scrolls.
        for scene in ["add-dialog-pop", "ja-add-dialog-pop", "add-dialog-google", "ja-add-dialog-google", "add-dialog-error", "ja-add-dialog-error"] {
            check_in(scene, "add-dialog", w, h, &["btn-dialog-close", "btn-back", "field-display-name", "btn-add-account"]);
        }
    }
}

#[test]
fn add_dialog_long_error_is_capped_and_in_view() {
    for (w, h) in ADD_SIZES {
        for scene in ["add-dialog-error", "ja-add-dialog-error"] {
            let (tree, _) = render(scene, w, h);
            let d = rect(find(&tree, "add-dialog").expect("no add-dialog"));
            let e = rect(find(&tree, "dialog-error").unwrap_or_else(|| panic!("{scene}: no dialog-error")));
            assert!(e[3] > 0.0 && inside(e, d), "{scene} at {w}x{h}: dialog-error {e:?} is not inside the dialog {d:?}");
            // Three BODY lines, with a little slack.
            assert!(e[3] <= 66.0, "{scene} at {w}x{h}: dialog-error is {} pt tall, more than 3 lines", e[3]);
            let win = [0.0, 0.0, w as f64, h as f64];
            assert!(inside(d, win), "{scene} at {w}x{h}: dialog {d:?} is outside the window");
            let b = rect(find(&tree, "btn-add-account").expect("no btn-add-account"));
            assert!(inside(b, win), "{scene} at {w}x{h}: Add account {b:?} is outside the window");
            assert!(b[1] >= e[1] + e[3] - 0.5, "{scene} at {w}x{h}: Add account {b:?} overlaps the error {e:?}");
        }
    }
}

/// Renders `scene` at `w`×`h` to a screenshot and a tree; returns the tree, the RGBA pixels,
/// the image width in pixels and the scale (pixels per point).
fn snap(scene: &str, w: u32, h: u32) -> (Value, Vec<u8>, usize, f64) {
    let dir = render_dir("snap", scene, w, h);
    std::fs::create_dir_all(&dir).unwrap();
    let (tree, png_path) = (dir.join("tree.json"), dir.join("snap.png"));
    let out = Command::new(env!("CARGO_BIN_EXE_local-email-client"))
        .args(["--scene", scene, "--size", &format!("{w}x{h}"), "--settle", "--snap"])
        .arg(&png_path)
        .arg("--tree")
        .arg(&tree)
        .env("HOME", &dir)
        .env("TMPDIR", &dir)
        // Windows: its temp folder (TMP, then TEMP) and app data folders, never the real ones.
        .env("TMP", &dir)
        .env("TEMP", &dir)
        .env("LOCALAPPDATA", &dir)
        .env("APPDATA", &dir)
        .env_remove("LOCAL_EMAIL_CLIENT_DB")
        .env_remove("LOCAL_EMAIL_CLIENT_CONFIG")
        .output()
        .expect("run the app headless");
    assert!(out.status.success(), "{scene} failed: {}", String::from_utf8_lossy(&out.stderr));
    let v = serde_json::from_slice(&std::fs::read(&tree).unwrap()).unwrap();
    let mut dec = png::Decoder::new(std::io::Cursor::new(std::fs::read(&png_path).unwrap()));
    dec.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = dec.read_info().unwrap();
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut buf).unwrap();
    assert_eq!(info.color_type, png::ColorType::Rgba, "{scene}: unexpected PNG colour type");
    std::fs::remove_dir_all(&dir).ok();
    let width = info.width as usize;
    (v, buf, width, width as f64 / w as f64)
}

/// How many separate runs of bright columns (mask bullets) the field keyed `key` draws, and the
/// field's height in points.
fn bullets(scene: &str, key: &str, h: u32) -> (usize, f64) {
    let (tree, px, width, scale) = snap(scene, 1280, h);
    let r = rect(find(&tree, key).unwrap_or_else(|| panic!("{scene}: no {key}")));
    // Inside the border and padding: 3 pt in from each edge.
    let (x0, x1) = (((r[0] + 3.0) * scale) as usize, ((r[0] + r[2] - 3.0) * scale) as usize);
    let (y0, y1) = (((r[1] + 3.0) * scale) as usize, ((r[1] + r[3] - 3.0) * scale) as usize);
    let bright = |x: usize| (y0..y1).any(|y| {
        let i = (y * width + x) * 4;
        (px[i] as u32 + px[i + 1] as u32 + px[i + 2] as u32) / 3 > 140
    });
    let mut runs = 0;
    let mut prev = false;
    for x in x0..x1 {
        let b = bright(x);
        if b && !prev {
            runs += 1;
        }
        prev = b;
    }
    (runs, r[3])
}

#[test]
fn password_fields_mask_one_bullet_per_character_on_one_line() {
    // One character typed: one bullet, not a fixed run of twelve. Account edit is taller than
    // 800 pt; at 1200 its password field is in view without scrolling.
    for (scene, key, win_h) in [("add-dialog-password-1", "field-password", 800), ("account-edit-password-1", "acct-password", 1200)] {
        let (runs, h) = bullets(scene, key, win_h);
        assert_eq!(runs, 1, "{scene}: {key} draws {runs} bullets for 1 character");
        assert!((h - 32.0).abs() < 0.5, "{scene}: {key} is {h} pt tall");
    }
    // Sixty characters: more bullets than the field shows, on one line; the field and the
    // dialog keep their size.
    let (runs, h) = bullets("add-dialog-password-60", "field-password", 800);
    assert!(runs > 20, "a 60-character password draws only {runs} bullets");
    assert!((h - 32.0).abs() < 0.5, "field-password is {h} pt tall with 60 characters");
    let (short, _) = render("add-dialog-password-1", 1280, 800);
    let (long, _) = render("add-dialog-password-60", 1280, 800);
    let (a, b) = (rect(find(&short, "add-dialog").unwrap()), rect(find(&long, "add-dialog").unwrap()));
    assert_eq!(a, b, "the dialog changed size with the password length");
}

#[test]
fn japanese_main_window_controls_are_in_view() {
    for scene in ["redesign", "ja-redesign"] {
        let (tree, stderr) = render(scene, 1280, 800);
        assert!(!stderr.contains("0 pt tall"), "{scene}: a scroll viewport collapsed:\n{stderr}");
        let win = [0.0, 0.0, 1280.0, 800.0];
        for key in ["btn-compose", "btn-fetch", "auto-fetch", "btn-settings", "search", "btn-sort", "chip-hide-bounces", "date-any", "date-last7", "btn-star", "btn-delete", "btn-next", "btn-copy-code"] {
            let n = find(&tree, key).unwrap_or_else(|| panic!("{scene}: no {key}"));
            let r = rect(n);
            assert!(r[2] > 0.0 && r[3] > 0.0 && inside(r, win), "{scene}: {key} {r:?} is not in the window");
        }
        // The date choices keep one row, as in English.
        let dates = rect(find(&tree, "date-range").unwrap());
        assert!(dates[3] <= 40.0, "{scene}: the date row wrapped: {dates:?}");
    }
    let (tree, _) = render("ja-redesign", 1280, 800);
    assert_eq!(name_states(&tree, "mailbox-all").0, "受信トレイ");
    assert_eq!(name_states(&tree, "btn-settings").0, "設定");
}

/// The sync card's auto-fetch switch sits under Fetch now, inside the card, and shows its state:
/// on by default, off in the auto-fetch-off scenes.
#[test]
fn auto_fetch_switch_shows_on_and_off() {
    for (scene, on, name) in [
        ("redesign", true, "Fetch every 5 seconds"),
        ("auto-fetch-off", false, "Fetch every 5 seconds"),
        ("ja-auto-fetch-off", false, "5秒ごとに自動受信"),
    ] {
        let (tree, _) = render(scene, 1280, 800);
        let card = rect(find(&tree, "sync-card").unwrap_or_else(|| panic!("{scene}: no sync-card")));
        let (fetch, switch) = (rect(find(&tree, "btn-fetch").unwrap()), rect(find(&tree, "auto-fetch").unwrap()));
        assert!(inside(switch, card) && switch[3] >= 32.0, "{scene}: auto-fetch {switch:?} is not a full row in the card {card:?}");
        assert!(switch[1] >= fetch[1] + fetch[3] - 0.5 && switch[1] - (fetch[1] + fetch[3]) < 12.0, "{scene}: auto-fetch {switch:?} is not right under Fetch now {fetch:?}");
        let (label, states) = name_states(&tree, "auto-fetch");
        assert_eq!(label, name, "{scene}");
        assert!(states.iter().any(|s| s == if on { "checked" } else { "unchecked" }), "{scene}: {states:?}");
        let n = find(&tree, "auto-fetch").unwrap();
        assert!(n["actions"].as_array().is_some_and(|a| a.iter().any(|x| x == "click")), "{scene}: auto-fetch cannot be pressed");
    }
}

/// Japanese mail in ISO-2022-JP (raw headers and encoded-words), Shift_JIS and EUC-JP shows as
/// text in the list and the open reader, with no escape bytes left.
#[test]
fn legacy_japanese_charsets_show_as_text() {
    let (tree, stderr) = render("legacy-charsets", 1280, 800);
    let all = tree.to_string();
    assert!(!all.contains("\\u001b"), "escape bytes in the tree:\n{stderr}");
    for t in ["FAX 受信のお知らせ", "山田太郎", "会議の議事録", "請求書の送付について", "システム更新のお知らせ", "いつもご利用ありがとうございます。"] {
        assert!(all.contains(t), "{t} is not shown");
    }
    let subject = find(&tree, "reader-subject").expect("the reader is open");
    assert!(subject.to_string().contains("FAX 受信のお知らせ"), "reader subject: {subject}");
}

/// An HTML message renders formatted on its paper card, with the blocked-images banner listing
/// both remote image hosts and a pressable Trust button for each; no tags, scripts or hidden
/// preheader text reach the reader.
#[test]
fn html_mail_shows_formatted_with_the_blocked_images_banner() {
    let (tree, stderr) = render("html-mail", 1280, 800);
    assert!(!stderr.contains("0 pt tall"), "a scroll viewport collapsed:\n{stderr}");
    let win = [0.0, 0.0, 1280.0, 800.0];
    let banner = find(&tree, "images-banner").expect("the blocked-images banner");
    let b = rect(banner);
    assert!(b[3] > 0.0 && inside(b, win), "banner {b:?}");
    for key in ["btn-trust-img.shop.example.com", "btn-trust-track.example.net", "btn-view-mode"] {
        let n = find(&tree, key).unwrap_or_else(|| panic!("no {key}"));
        let r = rect(n);
        assert!(r[2] > 0.0 && inside(r, win), "{key} {r:?} is not in the window");
        let actions: Vec<&str> = n["actions"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
        assert!(actions.contains(&"click"), "{key} cannot be pressed: {actions:?}");
    }
    let body = find(&tree, "reader-html").expect("the HTML body");
    assert!(rect(body)[1] > b[1], "the banner is above the email content");
    let text = body.to_string();
    for t in ["Your order has shipped", "Track your parcel", "Tea set, qty 1", "¥4,800", "Thank you for shopping with us."] {
        assert!(text.contains(t), "{t} is not shown");
    }
    for t in ["<h1>", "<p>", "alert(", "color: red", "Preheader you never see"] {
        assert!(!text.contains(t), "{t} reached the reader");
    }
    assert!(find(&tree, "reader-body").is_none(), "the plain-text body is not shown in the HTML view");

    // Trusting the image host leaves only the tracking pixel's host in the banner.
    let (tree, _) = render("html-mail-trusted", 1280, 800);
    assert!(find(&tree, "btn-trust-track.example.net").is_some());
    assert!(find(&tree, "btn-trust-img.shop.example.com").is_none());

    // The toggle shows the plain-text version, without the banner.
    let (tree, _) = render("html-mail-plain", 1280, 800);
    assert!(find(&tree, "reader-body").is_some() && find(&tree, "reader-html").is_none() && find(&tree, "images-banner").is_none());

    let (tree, _) = render("ja-html-mail", 1280, 800);
    assert_eq!(name_states(&tree, "images-banner").0, "外部画像をブロックしました");
}

/// A public suffix in the banner is listed with the reason it can't be trusted and no Trust
/// button; a site under one keeps its button.
#[test]
fn public_suffix_hosts_are_listed_without_a_trust_button() {
    let (tree, stderr) = render("html-mail-shared", 1280, 800);
    assert!(!stderr.contains("0 pt tall"), "a scroll viewport collapsed:\n{stderr}");
    let win = [0.0, 0.0, 1280.0, 800.0];
    assert!(find(&tree, "blocked-host-s3.amazonaws.com").is_some(), "the suffix host is listed as blocked");
    assert!(find(&tree, "btn-trust-s3.amazonaws.com").is_none(), "no Trust button for a public suffix");
    let why = find(&tree, "blocked-shared-s3.amazonaws.com").expect("the reason it can't be trusted");
    assert!(why.to_string().contains("Shared by many sites, can't be trusted"), "{why}");
    let r = rect(why);
    assert!(r[2] > 0.0 && inside(r, win), "reason {r:?} is not in the window");
    let n = find(&tree, "btn-trust-user.github.io").expect("a Trust button for user.github.io");
    let actions: Vec<&str> = n["actions"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    assert!(actions.contains(&"click"), "user.github.io's Trust button cannot be pressed: {actions:?}");
    assert!(find(&tree, "blocked-shared-user.github.io").is_none());
}

/// Settings › Images lists the trusted domains, each with a Remove button inside the dialog.
#[test]
fn settings_images_lists_trusted_domains() {
    check_in("settings-images", "settings-dialog", 1280, 800, &["btn-untrust-cdn.example.org", "btn-untrust-img.shop.example.com", "settings-nav-images"]);
}

/// Settings › Images says that a domain shared by many sites can't be trusted, and what to
/// trust instead.
#[test]
fn settings_images_explains_that_shared_domains_cannot_be_trusted() {
    let (tree, stderr) = render("settings-images", 1280, 800);
    assert!(!stderr.contains("0 pt tall"), "{stderr}");
    assert!(tree.to_string().contains("Domains shared by many sites, like co.uk or github.io, can't be trusted"), "the note is shown");
}

/// A huge HTML message (20,000 table rows) draws only its first part, with a note and a
/// Show plain text button, so drawing can't stall the UI.
#[test]
fn huge_html_mail_draws_a_capped_part_with_a_plain_text_action() {
    let started = std::time::Instant::now();
    let (tree, stderr) = render("html-mail-huge", 1280, 800);
    assert!(!stderr.contains("0 pt tall"), "{stderr}");
    assert!(find(&tree, "reader-html").is_some());
    assert!(find(&tree, "reader-html-truncated").is_some(), "the note is shown");
    let btn = find(&tree, "btn-html-truncated-plain").expect("the Show plain text action");
    let actions: Vec<&str> = btn["actions"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    assert!(actions.contains(&"click"));
    let text = tree.to_string();
    assert!(text.contains("Item 10") && !text.contains("Item 19999"), "only the first part is drawn");
    assert!(started.elapsed() < std::time::Duration::from_secs(120), "took {:?}", started.elapsed());
}
