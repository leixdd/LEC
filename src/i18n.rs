//! The UI language: English or business Japanese. English text is the lookup key: `tr("Compose")`
//! is the Japanese text when the language is Japanese, else the English it was given. Templates
//! name their values (`trf!("Downloaded {n} of {total}", n = .., total = ..)`), so a translation
//! can put them in its own order; `pl` picks an English singular or plural key (Japanese maps
//! both to one text), and dates have their own functions.

use std::collections::HashMap;
use std::fmt::{Display, Write};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

/// A language the UI is drawn in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lang {
    En,
    Ja,
}

impl Lang {
    /// The BCP 47 tag.
    pub fn id(self) -> &'static str {
        match self {
            Lang::En => "en",
            Lang::Ja => "ja",
        }
    }
}

/// The Language setting: follow the system, or a fixed language.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LangPref {
    System,
    En,
    Ja,
}

/// The settings key of the Language setting.
pub const LANGUAGE_KEY: &str = "language";
/// The language the app last drew in, saved for the `--mcp` server (it has no UI to ask the
/// system with) when the setting is System.
pub const RESOLVED_KEY: &str = "language_resolved";

impl LangPref {
    pub const ALL: [LangPref; 3] = [LangPref::System, LangPref::En, LangPref::Ja];

    pub fn id(self) -> &'static str {
        match self {
            LangPref::System => "system",
            LangPref::En => "en",
            LangPref::Ja => "ja",
        }
    }

    pub fn from_id(id: &str) -> Option<LangPref> {
        LangPref::ALL.into_iter().find(|p| p.id() == id)
    }

    /// The language to draw in; `locale` is the system's preferred language tag (`ja-JP`).
    pub fn resolve(self, locale: Option<&str>) -> Lang {
        match self {
            LangPref::En => Lang::En,
            LangPref::Ja => Lang::Ja,
            LangPref::System => {
                let primary = locale.and_then(|l| l.split(['-', '_']).next());
                if primary.is_some_and(|p| p.eq_ignore_ascii_case("ja")) { Lang::Ja } else { Lang::En }
            }
        }
    }
}

/// The language read from the settings table, for processes without a UI (`--mcp`): the
/// setting, or for System the language the app last resolved it to (English if never).
pub fn stored(conn: &rusqlite::Connection) -> Lang {
    let get = |k| crate::db::get_setting(conn, k).ok().flatten();
    match get(LANGUAGE_KEY).as_deref().and_then(LangPref::from_id) {
        Some(LangPref::En) => Lang::En,
        Some(LangPref::Ja) => Lang::Ja,
        _ if get(RESOLVED_KEY).as_deref() == Some("ja") => Lang::Ja,
        _ => Lang::En,
    }
}

// ponytail: one process-wide language; the app has one window and one user.
static CURRENT: AtomicU8 = AtomicU8::new(0);

/// The language the UI draws in now.
pub fn lang() -> Lang {
    if CURRENT.load(Ordering::Relaxed) == 1 { Lang::Ja } else { Lang::En }
}

/// Switches the UI language, and Rune's with it: Japanese glyph forms for Han text, and Rune's
/// own menu labels (installed once by [`install_rune_labels`]). Returns whether it changed.
pub fn apply(l: Lang) -> bool {
    let changed = CURRENT.swap(l as u8, Ordering::Relaxed) != l as u8;
    rune::text::set_language(Some(l.id()));
    rune::labels::set_locale(l.id());
    changed
}

/// Names Rune's built-in labels (Edit and Window menus, text field menus) in the current language.
pub fn install_rune_labels() {
    rune::set_labels(|label| if lang() == Lang::Ja { rune_label_ja(label) } else { None });
}

fn rune_label_ja(label: rune::Label<'_>) -> Option<String> {
    use rune::Label as L;
    Some(match label {
        L::Cut => "カット".into(),
        L::Copy => "コピー".into(),
        L::Paste => "ペースト".into(),
        L::SelectAll => "すべてを選択".into(),
        L::Undo => "取り消す".into(),
        L::Redo => "やり直す".into(),
        L::LearnSpelling => "スペルを学習".into(),
        L::NoGuesses => "候補が見つかりません".into(),
        L::Spellcheck => "スペルチェック".into(),
        L::SpellcheckLanguages => "スペルチェックの言語".into(),
        L::Menu("Edit") => "編集".into(),
        L::Menu("Window") => "ウインドウ".into(),
        L::Minimize => "しまう".into(),
        L::Maximize => "最大化".into(),
        L::Restore => "元のサイズに戻す".into(),
        L::Zoom => "拡大／縮小".into(),
        L::Close => "閉じる".into(),
        L::BringAllToFront => "すべてを手前に移動".into(),
        L::StartDictation => "音声入力を開始…".into(),
        L::EmojiAndSymbols => "絵文字と記号".into(),
        L::About(app) => format!("{app}について"),
        L::Services => "サービス".into(),
        L::Hide(app) => format!("{app}を非表示"),
        L::HideOthers => "ほかを非表示".into(),
        L::ShowAll => "すべてを表示".into(),
        L::Quit(app) => format!("{app}を終了"),
        L::OpenLink => "リンクを開く".into(),
        L::CopyLink => "リンクをコピー".into(),
        L::SaveImageAs => "名前を付けて画像を保存…".into(),
        L::CopyImage => "画像をコピー".into(),
        L::CopyImageAddress => "画像のアドレスをコピー".into(),
        L::Clear => "消去".into(),
        L::CloseTab => "タブを閉じる".into(),
        L::Working => "処理中".into(),
        L::NeedsAttention => "要確認".into(),
        L::Unread => "未読".into(),
        L::Failed => "失敗".into(),
        L::Loading => "読み込み中".into(),
        L::Search(Some(name)) if !name.is_empty() => format!("{name}を検索"),
        L::Search(_) => "検索".into(),
        L::ZoomIn => "拡大".into(),
        L::ZoomOut => "縮小".into(),
        L::ZoomToFit => "全体を表示".into(),
        L::ContextMenu => "コンテキストメニュー".into(),
        _ => return None,
    })
}

/// `s` in the current language.
pub fn tr(s: &str) -> &str {
    tr_in(lang(), s)
}

/// `s` in `l`: the Japanese text for an English key, else `s` itself.
pub fn tr_in(l: Lang, s: &str) -> &str {
    match l {
        Lang::En => s,
        Lang::Ja => ja_table().get(s).copied().unwrap_or(s),
    }
}

/// The English key for `n` things: `one` for 1, else `other`.
pub fn pl(n: impl TryInto<i64>, one: &'static str, other: &'static str) -> &'static str {
    if n.try_into().ok() == Some(1) { one } else { other }
}

/// Fills `{name}` placeholders in `tpl` from `args`; unknown ones are left as they are.
pub fn fill(tpl: &str, args: &[(&str, &dyn Display)]) -> String {
    let mut out = String::with_capacity(tpl.len() + 16);
    let mut rest = tpl;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let hit = after.find('}').and_then(|j| args.iter().find(|(k, _)| *k == &after[..j]).map(|(_, v)| (v, j)));
        match hit {
            Some((v, j)) => {
                let _ = write!(out, "{v}");
                rest = &after[j + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `trf!(key, name = value, ..)`: `key` in the current language with its `{name}`s filled.
#[macro_export]
macro_rules! trf {
    ($key:expr $(, $name:ident = $val:expr)* $(,)?) => {
        $crate::i18n::fill($crate::i18n::tr($key), &[$((stringify!($name), &$val as &dyn ::std::fmt::Display)),*])
    };
}

// ---------- Dates ----------

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
/// Day 0 of the Unix epoch was a Thursday.
const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
const WEEKDAYS_JA: [&str; 7] = ["木", "金", "土", "日", "月", "火", "水"];

/// `Dec 3` / `12月3日`.
pub fn month_day(l: Lang, month: u8, day: u8) -> String {
    match l {
        Lang::En => format!("{} {day}", MONTHS[(month as usize).clamp(1, 12) - 1]),
        Lang::Ja => format!("{month}月{day}日"),
    }
}

/// `Thu, Dec 3, 2026 14:05` / `2026年12月3日(木) 14:05`; `weekday` counts from Thursday
/// (days since the epoch, mod 7).
pub fn full_date(l: Lang, year: u16, month: u8, day: u8, weekday: usize, hour: u8, minute: u8) -> String {
    match l {
        Lang::En => format!("{}, {} {day}, {year} {hour:02}:{minute:02}", WEEKDAYS[weekday % 7], MONTHS[(month as usize).clamp(1, 12) - 1]),
        Lang::Ja => format!("{year}年{month}月{day}日({}) {hour:02}:{minute:02}", WEEKDAYS_JA[weekday % 7]),
    }
}

// ---------- The Japanese table ----------

fn ja_table() -> &'static HashMap<&'static str, &'static str> {
    static TABLE: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    TABLE.get_or_init(|| JA.iter().copied().collect())
}

/// English key → business Japanese. Placeholders keep their names.
pub const JA: &[(&str, &str)] = &[
    // Mailboxes, filters, sorting, Settings sections
    ("Inbox", "受信トレイ"),
    ("Sent", "送信済み"),
    ("Unread", "未読"),
    ("Starred", "スター付き"),
    ("Codes & OTPs", "認証コード"),
    ("Bounces", "配信エラー"),
    ("Attachments", "添付ファイル"),
    ("Any time", "すべての期間"),
    ("Today", "今日"),
    ("Yesterday", "昨日"),
    ("Last 7 days", "過去7日間"),
    ("Newest first", "新しい順"),
    ("Oldest first", "古い順"),
    ("Sender A–Z", "差出人順 (A–Z)"),
    ("Unread first", "未読を先頭に表示"),
    ("Storage", "ストレージ"),
    ("Images", "画像"),
    ("Accounts", "アカウント"),
    ("Language", "言語"),
    // Sync status
    ("Up to date", "最新の状態です"),
    ("Checking server…", "サーバーを確認中…"),
    ("Syncing…", "同期中…"),
    ("Error", "エラー"),
    ("Never synced", "未同期"),
    ("Last sync {time}", "最終同期 {time}"),
    ("Downloaded {n} of {total}", "{total}件中{n}件をダウンロード済み"),
    ("Fetch now", "今すぐ受信"),
    ("Fetch every 5 seconds", "5秒ごとに自動受信"),
    ("Account settings", "アカウント設定"),
    ("Account settings…", "アカウント設定…"),
    // Sidebar and rails
    ("Account {email}", "アカウント {email}"),
    ("No accounts yet.", "アカウントはまだありません。"),
    ("Add account", "アカウントを追加"),
    ("✎  Compose", "✎  新規作成"),
    ("Compose", "新規作成"),
    ("Dismiss", "閉じる"),
    ("Sent ✓", "送信しました ✓"),
    ("MAILBOXES", "メールボックス"),
    ("TOP SENDERS", "主な差出人"),
    ("Messages from {addr}", "{addr} からのメッセージ"),
    ("Settings", "設定"),
    ("Tools", "ツール"),
    ("Show sidebar", "サイドバーを表示"),
    // Message list
    ("Sort: {order} ▾", "並べ替え: {order} ▾"),
    ("Search mail", "メールを検索"),
    ("Search  (from: subject: has:code is:unread …)", "検索  (from: subject: has:code is:unread …)"),
    ("Clear search", "検索をクリア"),
    ("Has attachment", "添付ファイルあり"),
    ("Hide bounces", "配信エラーを非表示"),
    ("Date", "期間"),
    ("{shown} shown of {total}", "{total}件中{shown}件を表示"),
    ("To: (no recipient)", "宛先: (宛先なし)"),
    ("To: {addr}", "宛先: {addr}"),
    ("Code {code}", "コード {code}"),
    ("Unread, ", "未読、"),
    ("(no subject)", "(件名なし)"),
    ("Mail Delivery System, {count} bounce", "Mail Delivery System、配信エラー {count}件"),
    ("Mail Delivery System, {count} bounces", "Mail Delivery System、配信エラー {count}件"),
    ("Add an account to get started.", "まずアカウントを追加してください。"),
    ("No messages match", "条件に一致するメッセージはありません"),
    ("Clear all filters", "すべてのフィルタを解除"),
    ("Messages", "メッセージ"),
    // Reader
    ("Deleted", "削除しました"),
    ("Undo", "元に戻す"),
    ("Select a message to read it", "メッセージを選択すると、ここに表示されます"),
    ("★ Unstar", "★ スターを外す"),
    ("☆ Star", "☆ スターを付ける"),
    ("Mark unread", "未読にする"),
    ("Mark read", "既読にする"),
    ("More from sender", "この差出人のメール"),
    ("View source", "ソースを表示"),
    ("Delete", "削除"),
    ("{pos} of {count}", "{pos} / {count}"),
    ("– of {count}", "– / {count}"),
    ("Previous message", "前のメッセージ"),
    ("Next message", "次のメッセージ"),
    ("to {to} · {date}", "宛先 {to} · {date}"),
    ("Verification code", "認証コード"),
    ("VERIFICATION CODE DETECTED", "認証コードを検出しました"),
    ("Valid {mins} minute · expires {time}", "有効期間 {mins}分 · {time} に期限切れ"),
    ("Valid {mins} minutes · expires {time}", "有効期間 {mins}分 · {time} に期限切れ"),
    ("Copied ✓", "コピーしました ✓"),
    ("Copy code", "コードをコピー"),
    ("Delivery failed", "配信に失敗しました"),
    ("Delivery failed: automatic notice from the mail server", "配信に失敗しました（メールサーバーからの自動通知）"),
    ("Recipient: {addr}", "宛先: {addr}"),
    ("Reason: {reason}", "理由: {reason}"),
    ("Hide bounces from list", "配信エラーを一覧に表示しない"),
    ("Open Bounces mailbox", "配信エラーのメールボックスを開く"),
    ("The message file is missing: {path}", "メッセージファイルが見つかりません: {path}"),
    // Dialogs
    ("Close", "閉じる"),
    ("STATS", "統計"),
    ("Total", "合計"),
    ("Downloaded", "ダウンロード済み"),
    ("Last sync", "最終同期"),
    ("Never", "未実行"),
    ("Status", "状態"),
    ("Error: {error}", "エラー: {error}"),
    ("DETAILS", "詳細"),
    ("Edit", "編集"),
    ("Name", "名前"),
    ("Email", "メールアドレス"),
    ("Protocol", "プロトコル"),
    ("Server", "サーバー"),
    ("Outgoing", "送信サーバー"),
    ("Username", "ユーザー名"),
    ("Folder", "フォルダ"),
    ("Remove account…", "アカウントを削除…"),
    ("Display name", "表示名"),
    ("{protocol} (cannot be changed)", "{protocol}（変更できません）"),
    ("Username (defaults to the email)", "ユーザー名（空欄の場合はメールアドレス）"),
    ("INCOMING MAIL", "受信メール"),
    ("OUTGOING MAIL (SMTP)", "送信メール (SMTP)"),
    ("Port", "ポート"),
    ("New app password", "新しいアプリパスワード"),
    ("New password", "新しいパスワード"),
    ("{label} (leave blank to keep the saved one)", "{label}（空欄の場合は保存済みのものを使用します）"),
    ("Unchanged", "変更なし"),
    ("Download folder", "ダウンロード先フォルダ"),
    ("Folder dialog failed: {error}", "フォルダ選択ダイアログを開けませんでした: {error}"),
    ("New mail goes here. Mail already downloaded stays where it is.", "新着メールはこのフォルダに保存されます。ダウンロード済みのメールは移動しません。"),
    ("Saving…", "保存中…"),
    ("Save", "保存"),
    ("Cancel", "キャンセル"),
    ("Message source", "メッセージのソース"),
    ("(The message file is missing.)", "(メッセージファイルが見つかりません。)"),
    ("Choose your account type.", "アカウントの種類を選択してください。"),
    ("Google account", "Google アカウント"),
    ("POP account settings", "POP アカウントの設定"),
    ("IMAP account settings", "IMAP アカウントの設定"),
    ("Back", "戻る"),
    ("← Back", "← 戻る"),
    ("App password", "アプリパスワード"),
    ("Password", "パスワード"),
    (
        "Create an app password at myaccount.google.com/apppasswords (needs 2-Step Verification).",
        "myaccount.google.com/apppasswords でアプリパスワードを作成してください（2 段階認証プロセスが必要です）。",
    ),
    ("Choose download folder…", "ダウンロード先フォルダを選択…"),
    ("The connection is always encrypted (SSL/TLS).", "接続は常に暗号化されます (SSL/TLS)。"),
    ("Settings sections", "設定の項目"),
    ("Remove account", "アカウントを削除"),
    ("Remove account?", "アカウントを削除しますか？"),
    (
        "The account, its messages in this app and its saved password are removed. Mail on the server is not touched.",
        "アカウント、このアプリ内のメッセージ、保存済みのパスワードが削除されます。サーバー上のメールは削除されません。",
    ),
    ("Also delete the {n} downloaded .eml file from {folder}", "{folder} にダウンロード済みの .eml ファイル {n} 件も削除する"),
    ("Also delete the {n} downloaded .eml files from {folder}", "{folder} にダウンロード済みの .eml ファイル {n} 件も削除する"),
    (
        "Only the files this account downloaded are deleted. The folder and any other files in it stay.",
        "削除されるのは、このアカウントがダウンロードしたファイルのみです。フォルダとその中のほかのファイルは残ります。",
    ),
    ("Removing…", "削除中…"),
    ("Security", "セキュリティ"),
    ("Outgoing mail signs in with the same username and password as incoming mail.", "送信メールは、受信メールと同じユーザー名とパスワードでサインインします。"),
    ("{email} account", "{email} のアカウント"),
    ("Outgoing {server} ({security})", "送信 {server} ({security})"),
    ("Edit…", "編集…"),
    // Settings › MCP
    ("Enable MCP server", "MCP サーバーを有効にする"),
    (
        "Lets LLM agents (Claude Desktop, Claude Code and other MCP clients) read the mail of the accounts ticked below. Read-only: agents cannot send, delete, move, flag or mark mail read.",
        "LLM エージェント（Claude Desktop、Claude Code、その他の MCP クライアント）が、下でチェックしたアカウントのメールを読み取れるようにします。読み取り専用のため、エージェントはメールの送信、削除、移動、フラグ付け、既読化を行えません。",
    ),
    ("ACCOUNTS AGENTS CAN READ", "エージェントが読み取れるアカウント"),
    ("The server is off: agents see no accounts.", "サーバーはオフです。エージェントからはどのアカウントも見えません。"),
    ("CLIENT CONFIG", "クライアント設定"),
    (
        "Add this to your MCP client's config. It starts this app as a server (no window).",
        "これを MCP クライアントの設定に追加してください。このアプリがサーバーとして（ウインドウなしで）起動します。",
    ),
    ("Copy config", "設定をコピー"),
    ("AGENT PROMPT", "エージェント用プロンプト"),
    (
        "Give this to your agent so it knows the tools, the search syntax and the limits.",
        "これをエージェントに渡すと、ツール、検索構文、制限事項を把握できます。",
    ),
    ("Copy prompt", "プロンプトをコピー"),
    // Settings › Language
    ("System ({language})", "システム（{language}）"),
    ("Choose the language of the app. System follows your computer's language.", "アプリの表示言語を選択します。「システム」を選ぶと、OS の言語設定に従います。"),
    ("Changes apply immediately.", "変更はすぐに反映されます。"),
    // Compose
    ("New message", "新規メッセージ"),
    ("From", "差出人"),
    ("To (separate addresses with commas)", "宛先（複数のアドレスはカンマで区切ります）"),
    ("Cc (optional)", "Cc（任意）"),
    ("Subject", "件名"),
    ("Message", "本文"),
    ("Write your message…", "本文を入力…"),
    ("Sending…", "送信中…"),
    ("Send", "送信"),
    // Settings › Storage
    ("Refresh", "更新"),
    ("Calculating…", "計算中…"),
    ("Could not measure storage: {error}", "ストレージを計測できませんでした: {error}"),
    ("SYSTEM STORAGE", "システムストレージ"),
    ("Disk {pct}% used", "ディスク使用率 {pct}%"),
    ("Total {size}", "合計 {size}"),
    ("Used {size}", "使用済み {size}"),
    ("Free {size}", "空き {size}"),
    ("The volume's size is not available.", "ボリュームのサイズを取得できません。"),
    ("DATABASE", "データベース"),
    ("In-memory database (no file)", "メモリ内データベース（ファイルなし）"),
    ("{total} on disk  (mail.db {db} · WAL {wal} · SHM {shm})", "ディスク上 {total}  (mail.db {db} · WAL {wal} · SHM {shm})"),
    ("Database pages in use", "使用中のデータベースページ"),
    ("{used} used of {allocated} allocated · {free} reclaimable (free pages)", "割り当て {allocated} のうち {used} を使用 · {free} を解放可能（空きページ）"),
    ("Location", "場所"),
    ("In memory", "メモリ内"),
    // Validation and notices (ui.rs)
    ("Please fill in the outgoing (SMTP) server.", "送信 (SMTP) サーバーを入力してください。"),
    ("Not a valid server name: {host}", "有効なサーバー名ではありません: {host}"),
    ("The outgoing port must be a number from 1 to 65535.", "送信ポートには 1〜65535 の数値を入力してください。"),
    ("Could not save the sent copy: {error}", "送信済みメールの控えを保存できませんでした: {error}"),
    ("Could not store the sent copy: {error}", "送信済みメールの控えを登録できませんでした: {error}"),
    ("Database error: {error}", "データベースエラー: {error}"),
    ("Could not import accounts.json: {error}", "accounts.json を読み込めませんでした: {error}"),
    ("Could not read settings: {error}", "設定を読み込めませんでした: {error}"),
    ("Could not open the mail database ({location}): {error}", "メールデータベースを開けませんでした ({location}): {error}"),
    ("Could not open the mail database: {error}", "メールデータベースを開けませんでした: {error}"),
    ("Could not import existing .eml files: {error}", "既存の .eml ファイルを取り込めませんでした: {error}"),
    ("Could not store a message: {error}", "メッセージを登録できませんでした: {error}"),
    ("Could not start fetch: {error}", "受信を開始できませんでした: {error}"),
    ("Please fill in the display name.", "表示名を入力してください。"),
    ("Please fill in the email.", "メールアドレスを入力してください。"),
    ("Please fill in the host.", "サーバーを入力してください。"),
    ("Please fill in the username.", "ユーザー名を入力してください。"),
    ("Please fill in the password.", "パスワードを入力してください。"),
    ("Port must be a number.", "ポートには数値を入力してください。"),
    ("Port must be a number from 1 to 65535.", "ポートには 1〜65535 の数値を入力してください。"),
    ("Please choose a download folder.", "ダウンロード先フォルダを選択してください。"),
    ("Saving password…", "パスワードを保存中…"),
    ("Could not save password: {error}", "パスワードを保存できませんでした: {error}"),
    ("Could not save the account: the mail database is not open.", "アカウントを保存できませんでした: メールデータベースが開かれていません。"),
    ("Could not save the account: {error}", "アカウントを保存できませんでした: {error}"),
    ("{email} already has an account using {protocol}.", "{email} には {protocol} を使用するアカウントがすでにあります。"),
    ("That folder is already used by {name}. Choose another folder.", "このフォルダは {name} で使用されています。別のフォルダを選択してください。"),
    ("Wait for the current fetch to finish.", "現在の受信が完了するまでお待ちください。"),
    ("Wait for the message to finish sending.", "メッセージの送信が完了するまでお待ちください。"),
    ("Wait for the save to finish.", "保存が完了するまでお待ちください。"),
    ("Could not remove the account: {error}", "アカウントを削除できませんでした: {error}"),
    ("Could not start: {error}", "開始できませんでした: {error}"),
    ("Removed {account}.", "{account} を削除しました。"),
    (" Deleted {n} file.", " ファイルを {n} 件削除しました。"),
    (" Deleted {n} files.", " ファイルを {n} 件削除しました。"),
    (" {n} problem: {list}", " 問題 {n} 件: {list}"),
    (" {n} problems: {list}", " 問題 {n} 件: {list}"),
    ("The mail database is not open.", "メールデータベースが開かれていません。"),
    ("Settings saved, but the new password was not: {error}", "設定は保存しましたが、新しいパスワードは保存できませんでした: {error}"),
    ("Add an account first.", "先にアカウントを追加してください。"),
    ("Add at least one recipient in To.", "宛先に 1 件以上のアドレスを入力してください。"),
    ("Not ready to send yet. Try again in a moment.", "まだ送信できません。しばらくしてからもう一度お試しください。"),
    ("Could not start sending: {error}", "送信を開始できませんでした: {error}"),
    ("Sent, but {warning}", "送信しましたが、{warning}"),
    // Mail errors (lib.rs, db.rs); raw server text is appended unchanged
    ("No saved password for this account", "このアカウントのパスワードが保存されていません"),
    ("Could not read password: {error}", "パスワードを読み込めませんでした: {error}"),
    ("Could not remove the saved password: {error}", "保存済みのパスワードを削除できませんでした: {error}"),
    ("Kept (outside {folder}): {path}", "残しました（{folder} の外にあります）: {path}"),
    ("Kept (not a regular file): {path}", "残しました（通常のファイルではありません）: {path}"),
    ("Could not delete {path}: {error}", "{path} を削除できませんでした: {error}"),
    ("Cannot resolve {host}: {error}", "{host} の名前を解決できません: {error}"),
    ("Cannot resolve {host}", "{host} の名前を解決できません"),
    ("Cannot connect to {host}:{port}: {error}", "{host}:{port} に接続できません: {error}"),
    ("Invalid host: {host}", "無効なホスト名です: {host}"),
    ("Server sent an oversized response (a line over {max} bytes)", "サーバーから大きすぎる応答を受信しました（1 行が {max} バイトを超えています）"),
    ("Server sent an oversized response (a message over {max} bytes)", "サーバーから大きすぎる応答を受信しました（メッセージが {max} バイトを超えています）"),
    ("Server sent an oversized response (a literal of {n} bytes, limit {max})", "サーバーから大きすぎる応答を受信しました（リテラル {n} バイト、上限 {max}）"),
    ("Server sent an oversized response (a response over {max} bytes)", "サーバーから大きすぎる応答を受信しました（応答が {max} バイトを超えています）"),
    ("Server sent an oversized response (a reply over {max} bytes)", "サーバーから大きすぎる応答を受信しました（応答が {max} バイトを超えています）"),
    ("Connection closed by server", "サーバーが接続を閉じました"),
    ("Read failed: {error}", "読み込みに失敗しました: {error}"),
    ("Write failed: {error}", "書き込みに失敗しました: {error}"),
    ("Username must not contain line breaks or NUL characters.", "ユーザー名に改行や NUL 文字は使用できません。"),
    ("Password must not contain line breaks or NUL characters.", "パスワードに改行や NUL 文字は使用できません。"),
    ("Name must not contain line breaks or NUL characters.", "名前に改行や NUL 文字は使用できません。"),
    ("Subject must not contain line breaks or NUL characters.", "件名に改行や NUL 文字は使用できません。"),
    ("Server greeting", "サーバーの応答"),
    ("Login failed", "ログインに失敗しました"),
    ("Login failed: {error}", "ログインに失敗しました: {error}"),
    ("UIDL failed", "UIDL に失敗しました"),
    ("RETR failed", "RETR に失敗しました"),
    ("Save failed: {error}", "保存に失敗しました: {error}"),
    ("Server greeting: {line}", "サーバーの応答: {line}"),
    ("Not a valid email address: {addr}", "有効なメールアドレスではありません: {addr}"),
    ("Add at least one recipient.", "宛先を 1 件以上指定してください。"),
    ("Unexpected server reply: {line}", "サーバーから予期しない応答がありました: {line}"),
    ("The server does not offer STARTTLS. Try SSL/TLS on port 465.", "サーバーが STARTTLS に対応していません。ポート 465 の SSL/TLS をお試しください。"),
    ("STARTTLS: the server sent data before TLS started", "STARTTLS: TLS の開始前にサーバーからデータが送信されました"),
    ("The server offers no supported sign-in method ({methods})", "サーバーに対応しているサインイン方式がありません ({methods})"),
    ("Recipient {addr} refused", "宛先 {addr} が拒否されました"),
    ("Message refused", "メッセージが拒否されました"),
    ("No outgoing server is set for this account (Settings › Accounts).", "このアカウントには送信サーバーが設定されていません（設定 › アカウント）。"),
    ("Could not read {path}: {error}", "{path} を読み込めませんでした: {error}"),
    ("Could not parse {path}: {error}", "{path} を解析できませんでした: {error}"),
    // HTML mail and remote images
    ("Show plain text", "テキストで表示"),
    ("Show formatted", "書式付きで表示"),
    ("Remote images blocked", "外部画像をブロックしました"),
    ("Images from {n} domain were not loaded, so the sender cannot tell you opened this message. Trust a domain to always load its images.", "{n} 件のドメインの画像を読み込んでいません。そのため、送信者はこのメッセージが開かれたことを知ることができません。ドメインを信頼すると、その画像を常に読み込みます。"),
    ("Images from {n} domains were not loaded, so the sender cannot tell you opened this message. Trust a domain to always load its images.", "{n} 件のドメインの画像を読み込んでいません。そのため、送信者はこのメッセージが開かれたことを知ることができません。ドメインを信頼すると、その画像を常に読み込みます。"),
    ("Trust", "信頼する"),
    ("Always load images from {host}", "{host} の画像を常に読み込む"),
    ("Shared by many sites, can't be trusted", "多くのサイトで共有されているため信頼できません"),
    ("Loading image…", "画像を読み込み中…"),
    ("Loading message…", "メッセージを読み込み中…"),
    ("This message is too long to show formatted in full. The rest is in the plain-text view.", "このメッセージは長すぎるため、書式付きではすべてを表示できません。続きはテキスト表示でご覧ください。"),
    ("This message's HTML is too large to show formatted, so its plain text is shown.", "このメッセージの HTML は大きすぎて書式付きで表示できないため、テキストで表示しています。"),
    ("This message could not be shown formatted, so its plain text is shown.", "このメッセージを書式付きで表示できなかったため、テキストで表示しています。"),
    ("This message is taking long to show formatted, so its plain text is shown for now.", "このメッセージの書式付き表示に時間がかかっているため、ひとまずテキストで表示しています。"),
    ("Image blocked", "画像をブロックしました"),
    ("Image unavailable", "画像を表示できません"),
    ("Image failed to load", "画像を読み込めませんでした"),
    ("Remote images in HTML mail are blocked unless their domain is trusted, so senders cannot tell when you open a message. Images sent inside the message always show.", "HTML メールの外部画像は、ドメインを信頼するまでブロックされます。これにより、送信者はメッセージが開かれたことを知ることができません。メッセージに含まれる画像は常に表示されます。"),
    ("TRUSTED DOMAINS", "信頼済みのドメイン"),
    ("No trusted domains yet. Trust one from the banner above a message's blocked images.", "信頼済みのドメインはまだありません。メッセージのブロックされた画像の上に表示されるバナーから信頼できます。"),
    ("Remove", "削除"),
    ("Stop loading images from {host}", "{host} の画像の読み込みを停止"),
    ("A trusted domain covers its subdomains: trusting example.com also loads images from cdn.example.com, but not from notexample.com.", "信頼したドメインにはサブドメインも含まれます。example.com を信頼すると cdn.example.com の画像も読み込みますが、notexample.com は含まれません。"),
    ("Domains shared by many sites, like co.uk or github.io, can't be trusted: trust the site itself, like example.co.uk or user.github.io.", "co.uk や github.io のように多くのサイトで共有されているドメインは信頼できません。example.co.uk や user.github.io のように、サイト自体を信頼してください。"),
    // MCP tool errors
    ("MCP access is disabled. Turn it on in the app: Settings › MCP.", "MCP アクセスは無効です。アプリの「設定 › MCP」で有効にしてください。"),
    ("Account {id} is not enabled for MCP (Settings › MCP).", "アカウント {id} は MCP で有効になっていません（設定 › MCP）。"),
    ("`account` (an account id) is required.", "`account`（アカウント ID）は必須です。"),
    ("Unknown folder {folder}: use INBOX or SENT.", "不明なフォルダ {folder} です。INBOX または SENT を指定してください。"),
    ("`id` (a message id) is required.", "`id`（メッセージ ID）は必須です。"),
    ("No message with id {id}.", "ID {id} のメッセージはありません。"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn english_is_the_key_and_japanese_the_translation() {
        assert_eq!(tr_in(Lang::En, "Compose"), "Compose");
        assert_eq!(tr_in(Lang::Ja, "Compose"), "新規作成");
        assert_eq!(tr_in(Lang::Ja, "Settings"), "設定");
        // Text that is not a key (a subject, a server reply) is never changed.
        assert_eq!(tr_in(Lang::Ja, "Quarterly numbers"), "Quarterly numbers");
    }

    #[test]
    fn the_japanese_table_is_complete_and_keeps_every_placeholder() {
        let mut seen = std::collections::HashSet::new();
        let names = |s: &str| {
            let mut v: Vec<String> = s.split('{').skip(1).filter_map(|p| p.split_once('}').map(|(n, _)| n.to_string())).collect();
            v.sort();
            v
        };
        for (en, ja) in JA {
            assert!(seen.insert(*en), "duplicate key {en:?}");
            assert!(!ja.trim().is_empty(), "empty translation for {en:?}");
            assert_eq!(names(en), names(ja), "placeholders differ for {en:?}");
        }
    }

    /// Every literal key passed to `tr`, `trf!`, `tr_in` or `pl` in the sources has a translation.
    #[test]
    fn every_key_in_the_sources_is_translated() {
        let sources = [
            include_str!("ui.rs"),
            include_str!("ui/view.rs"),
            include_str!("ui/view/body.rs"),
            include_str!("lib.rs"),
            include_str!("db.rs"),
            include_str!("mcp.rs"),
        ];
        let table = ja_table();
        let mut missing = Vec::new();
        for src in sources {
            for key in keys_in(src) {
                if !table.contains_key(key.as_str()) {
                    missing.push(key);
                }
            }
        }
        assert!(missing.is_empty(), "no Japanese for: {missing:#?}");
    }

    /// The string literals right after `tr(`, `trf!(`, `tr_in(lang, ` and in `pl(n, ..)`.
    fn keys_in(src: &str) -> Vec<String> {
        let mut out = Vec::new();
        for (i, _) in src.match_indices('(') {
            let start = src[..i].rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == '!')).map_or(0, |j| j + 1);
            let name = &src[start..i];
            let lits = match name {
                "tr" | "trf!" | "tr_in" => 1,
                "pl" => 2,
                _ => continue,
            };
            let mut rest = &src[i + 1..];
            // `tr_in` and `pl` take the language or the count first.
            if name == "tr_in" || name == "pl" {
                let Some(c) = rest.find(',') else { continue };
                rest = &rest[c + 1..];
            }
            // `tr(if a { "x" } else { "y" })`: every literal up to the closing parenthesis.
            if name == "tr" && rest.trim_start().starts_with("if ") {
                let mut depth = 1;
                let end = rest.find(|c| {
                    depth += match c {
                        '(' => 1,
                        ')' => -1,
                        _ => 0,
                    };
                    depth == 0
                });
                let arg = &rest[..end.unwrap_or(rest.len())];
                // The branch values, `{ "x" }`; not literals in the condition.
                let parts: Vec<&str> = arg.split('"').collect();
                for k in (1..parts.len()).step_by(2) {
                    if parts[k - 1].trim_end().ends_with('{') {
                        out.push(parts[k].to_string());
                    }
                }
                continue;
            }
            for _ in 0..lits {
                let t = rest.trim_start();
                let Some(body) = t.strip_prefix('"') else { break };
                let mut s = String::new();
                let mut chars = body.char_indices();
                let mut end = body.len();
                while let Some((k, c)) = chars.next() {
                    match c {
                        '\\' => match chars.next().map(|x| x.1) {
                            Some('n') => s.push('\n'),
                            Some(o) => s.push(o),
                            None => {}
                        },
                        '"' => {
                            end = k + 1;
                            break;
                        }
                        c => s.push(c),
                    }
                }
                out.push(s);
                rest = body[end..].trim_start().strip_prefix(',').unwrap_or(&body[end..]);
            }
        }
        out
    }

    #[test]
    fn templates_fill_named_values_in_either_order() {
        assert_eq!(fill(tr_in(Lang::En, "{shown} shown of {total}"), &[("shown", &3), ("total", &10)]), "3 shown of 10");
        assert_eq!(fill(tr_in(Lang::Ja, "{shown} shown of {total}"), &[("shown", &3), ("total", &10)]), "10件中3件を表示");
        assert_eq!(fill("{a} {unknown}", &[("a", &"x")]), "x {unknown}");
    }

    #[test]
    fn plurals_pick_the_english_form_and_japanese_has_one() {
        let key = |n: usize| pl(n, " Deleted {n} file.", " Deleted {n} files.");
        assert_eq!(fill(key(1), &[("n", &1)]), " Deleted 1 file.");
        assert_eq!(fill(key(3), &[("n", &3)]), " Deleted 3 files.");
        assert_eq!(fill(tr_in(Lang::Ja, key(1)), &[("n", &1)]), " ファイルを 1 件削除しました。");
        assert_eq!(fill(tr_in(Lang::Ja, key(3)), &[("n", &3)]), " ファイルを 3 件削除しました。");
        assert_eq!(pl(-1i64, "one", "other"), "other");
    }

    #[test]
    fn dates_in_both_languages() {
        assert_eq!(month_day(Lang::En, 12, 3), "Dec 3");
        assert_eq!(month_day(Lang::Ja, 12, 3), "12月3日");
        // 2026-12-03 was a Thursday: weekday index 0.
        assert_eq!(full_date(Lang::En, 2026, 12, 3, 0, 14, 5), "Thu, Dec 3, 2026 14:05");
        assert_eq!(full_date(Lang::Ja, 2026, 12, 3, 0, 14, 5), "2026年12月3日(木) 14:05");
        assert_eq!(full_date(Lang::Ja, 2026, 1, 4, 3, 9, 0), "2026年1月4日(日) 09:00");
    }

    #[test]
    fn system_follows_the_primary_language() {
        assert_eq!(LangPref::System.resolve(Some("ja-JP")), Lang::Ja);
        assert_eq!(LangPref::System.resolve(Some("ja")), Lang::Ja);
        assert_eq!(LangPref::System.resolve(Some("en-US")), Lang::En);
        assert_eq!(LangPref::System.resolve(Some("jam")), Lang::En);
        assert_eq!(LangPref::System.resolve(None), Lang::En);
        assert_eq!(LangPref::Ja.resolve(Some("en-US")), Lang::Ja);
        assert_eq!(LangPref::En.resolve(Some("ja-JP")), Lang::En);
        for p in LangPref::ALL {
            assert_eq!(LangPref::from_id(p.id()), Some(p));
        }
    }

    #[test]
    fn stored_language_for_the_mcp_server() {
        let conn = crate::db::open(&crate::db::memory_location()).unwrap();
        assert_eq!(stored(&conn), Lang::En);
        crate::db::set_setting(&conn, RESOLVED_KEY, "ja").unwrap();
        assert_eq!(stored(&conn), Lang::Ja, "System uses what the app resolved");
        crate::db::set_setting(&conn, LANGUAGE_KEY, "en").unwrap();
        assert_eq!(stored(&conn), Lang::En);
        crate::db::set_setting(&conn, LANGUAGE_KEY, "ja").unwrap();
        crate::db::set_setting(&conn, RESOLVED_KEY, "en").unwrap();
        assert_eq!(stored(&conn), Lang::Ja);
    }

    #[test]
    fn rune_labels_in_japanese() {
        assert_eq!(rune_label_ja(rune::Label::Copy).as_deref(), Some("コピー"));
        assert_eq!(rune_label_ja(rune::Label::Menu("Edit")).as_deref(), Some("編集"));
        assert_eq!(rune_label_ja(rune::Label::Quit("Local Email Client")).as_deref(), Some("Local Email Clientを終了"));
        assert_eq!(rune_label_ja(rune::Label::Key("Shift")), None);
    }
}
