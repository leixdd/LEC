//! Tests for `packaging/linux/install.sh`, the per-user Linux install that build.sh stages in
//! dist/linux: install, upgrade while the app runs, and uninstall, all in a temporary HOME
//! whose path has spaces. Linux only.
#![cfg(target_os = "linux")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const APP: &str = "local-email-client";

fn repo(rel: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(rel)
}

/// A fresh folder under cargo's test temp dir, named after the test, with a space in it.
fn scratch(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("linux install {name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn system_binary(name: &str) -> PathBuf {
    ["/usr/bin", "/bin"]
        .iter()
        .map(|d| Path::new(d).join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| panic!("no {name} binary found"))
}

/// A dist/linux folder as build.sh makes it, with `binary` standing in for the app.
fn make_dist(dir: &Path, binary: &Path) {
    fs::create_dir_all(dir).unwrap();
    fs::copy(repo("packaging/linux/install.sh"), dir.join("install.sh")).unwrap();
    fs::copy(
        repo(&format!("packaging/linux/{APP}.svg")),
        dir.join(format!("{APP}.svg")),
    )
    .unwrap();
    fs::copy(
        repo(&format!("{APP}.desktop")),
        dir.join(format!("{APP}.desktop")),
    )
    .unwrap();
    fs::copy(binary, dir.join(APP)).unwrap();
}

fn run(dist: &Path, home: &Path, data_home: Option<&Path>, args: &[&str]) -> Output {
    let mut cmd = Command::new("bash");
    cmd.arg(dist.join("install.sh"))
        .args(args)
        .env("HOME", home)
        .stdin(Stdio::null());
    match data_home {
        Some(d) => cmd.env("XDG_DATA_HOME", d),
        None => cmd.env_remove("XDG_DATA_HOME"),
    };
    let out = cmd.output().unwrap();
    eprintln!(
        "install.sh {args:?}:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// The program path an `Exec=` value names, undoing the Desktop Entry escapes: first the
/// string-value escapes, then the quoting rules for an argument in double quotes.
fn exec_program(value: &str) -> String {
    let mut unescaped = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('s') => unescaped.push(' '),
                Some('n') => unescaped.push('\n'),
                Some('t') => unescaped.push('\t'),
                Some('r') => unescaped.push('\r'),
                Some('\\') => unescaped.push('\\'),
                Some(o) => {
                    unescaped.push('\\');
                    unescaped.push(o);
                }
                None => unescaped.push('\\'),
            }
        } else {
            unescaped.push(c);
        }
    }
    let inner = unescaped
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or_else(|| panic!("Exec is not one quoted argument: {value}"));
    let mut program = String::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => program.push(chars.next().expect("dangling backslash in Exec")),
            '"' | '`' | '$' => panic!("unescaped {c} in Exec: {value}"),
            '%' => {
                assert_eq!(chars.next(), Some('%'), "lone % in Exec: {value}");
                program.push('%');
            }
            _ => program.push(c),
        }
    }
    program
}

fn desktop_value(entry: &str, key: &str) -> Option<String> {
    entry
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{key}=")).map(str::to_string))
}

struct Installed {
    bin: PathBuf,
    desktop: PathBuf,
    icon: PathBuf,
}

fn installed(home: &Path, data_home: &Path) -> Installed {
    Installed {
        bin: home.join(".local/bin").join(APP),
        desktop: data_home
            .join("applications")
            .join(format!("{APP}.desktop")),
        icon: data_home.join(format!("icons/hicolor/scalable/apps/{APP}.svg")),
    }
}

fn check_desktop_entry(files: &Installed, data_home: &Path) {
    let entry = fs::read_to_string(&files.desktop).unwrap();
    let exec = desktop_value(&entry, "Exec").expect("no Exec line");
    assert_eq!(
        Path::new(&exec_program(&exec)),
        files.bin,
        "Exec must name the installed binary"
    );
    assert_eq!(desktop_value(&entry, "Terminal").as_deref(), Some("false"));
    let icon = desktop_value(&entry, "Icon").expect("no Icon line");
    assert!(
        data_home
            .join(format!("icons/hicolor/scalable/apps/{icon}.svg"))
            .is_file(),
        "Icon={icon} does not resolve in the user's hicolor theme"
    );
    // desktop-file-validate is optional (desktop-file-utils); skip the check without it.
    if let Ok(out) = Command::new("desktop-file-validate")
        .arg(&files.desktop)
        .output()
    {
        assert!(
            out.status.success() && out.stdout.is_empty(),
            "desktop-file-validate: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn install_upgrade_while_running_and_uninstall() {
    let root = scratch("cycle");
    let home = root.join("my home");
    let data_home = home.join("xdg data");
    fs::create_dir_all(&home).unwrap();

    // Mail data, config and an unrelated launcher entry that must survive everything.
    let mail_db = data_home.join(APP).join("mail.db");
    let config = home.join(".config").join(APP).join("accounts.json");
    let other_entry = data_home.join("applications/other.desktop");
    for f in [&mail_db, &config, &other_entry] {
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(f, b"keep me").unwrap();
    }

    let sleep = system_binary("sleep");
    let tru = system_binary("true");
    let dist1 = root.join("dist one");
    let dist2 = root.join("dist two");
    make_dist(&dist1, &sleep);
    make_dist(&dist2, &tru);
    let files = installed(&home, &data_home);

    // First install.
    let out = run(&dist1, &home, Some(&data_home), &[]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Installed Local Email Client"));
    assert_eq!(fs::read(&files.bin).unwrap(), fs::read(&sleep).unwrap());
    assert_eq!(
        fs::read(&files.icon).unwrap(),
        fs::read(repo(&format!("packaging/linux/{APP}.svg"))).unwrap()
    );
    check_desktop_entry(&files, &data_home);

    // Upgrade while the installed binary is running ("text file busy" if written in place).
    let mut running = Command::new(&files.bin).arg("30").spawn().unwrap();
    let out = run(&dist2, &home, Some(&data_home), &[]);
    running.kill().unwrap();
    running.wait().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("Upgraded Local Email Client"));
    assert_eq!(fs::read(&files.bin).unwrap(), fs::read(&tru).unwrap());
    check_desktop_entry(&files, &data_home);
    let leftovers: Vec<_> = [
        files.bin.parent().unwrap(),
        files.desktop.parent().unwrap(),
        files.icon.parent().unwrap(),
    ]
    .iter()
    .flat_map(|d| fs::read_dir(d).unwrap())
    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
    .filter(|n| n.contains(".tmp.") || n.contains(".new."))
    .collect();
    assert!(
        leftovers.is_empty(),
        "temporary files left behind: {leftovers:?}"
    );

    // Uninstall removes exactly the three installed files.
    let out = run(&dist2, &home, Some(&data_home), &["--uninstall"]);
    assert!(out.status.success());
    for f in [&files.bin, &files.desktop, &files.icon] {
        assert!(!f.exists(), "{} still there after --uninstall", f.display());
    }
    for f in [&mail_db, &config, &other_entry] {
        assert_eq!(fs::read(f).unwrap(), b"keep me", "{} changed", f.display());
    }

    // Uninstalling again is harmless.
    let out = run(&dist2, &home, Some(&data_home), &["--uninstall"]);
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("nothing to remove"));
}

#[test]
fn default_data_home_and_awkward_characters_in_the_path() {
    let root = scratch("quoting");
    let home = root.join("it's my \"home\" $HOME `x` 100% \\ here");
    fs::create_dir_all(&home).unwrap();
    let dist = root.join("dist");
    make_dist(&dist, &system_binary("true"));

    let out = run(&dist, &home, None, &[]);
    assert!(out.status.success());
    let data_home = home.join(".local/share");
    let files = installed(&home, &data_home);
    assert!(files.bin.is_file() && files.icon.is_file());
    check_desktop_entry(&files, &data_home);
    // The binary the entry names really is the one that runs.
    let entry = fs::read_to_string(&files.desktop).unwrap();
    let program = exec_program(&desktop_value(&entry, "Exec").unwrap());
    assert!(Command::new(program).status().unwrap().success());
}

#[test]
fn incomplete_dist_installs_nothing() {
    let root = scratch("incomplete");
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    let dist = root.join("dist");
    make_dist(&dist, &system_binary("true"));
    fs::remove_file(dist.join(APP)).unwrap();

    let out = run(&dist, &home, None, &[]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("./build.sh"));
    assert!(
        !home.join(".local").exists(),
        "nothing may be created when the install can't run"
    );
}

#[test]
fn unknown_option_is_refused() {
    let root = scratch("usage");
    let home = root.join("home");
    fs::create_dir_all(&home).unwrap();
    let dist = root.join("dist");
    make_dist(&dist, &system_binary("true"));

    let out = run(&dist, &home, None, &["--frobnicate"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(!home.join(".local").exists());
}
