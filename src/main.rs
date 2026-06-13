//! wp-installer-tui — Ratatui-based WordPress installer for cPanel servers.
//!
//! Wizard flow:
//!   Welcome -> Username -> Site details -> Admin details -> Confirm
//!   -> Installing (background thread, progress channel) -> Success / Failed
//!
//! Install steps (run as root):
//!   1. uapi Mysql create_database / create_user / set_privileges_on_database
//!   2. wp core download --locale=fa_IR --allow-root
//!   3. wp config create --allow-root
//!   4. wp core install --allow-root
//!   5. chown/chmod docroot for the cPanel user
//! On failure: rollback everything that was created.

use std::{
    fs,
    io::{self, Write},
    path::Path,
    process::Command,
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use rand::Rng;
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Gauge, List, ListItem, Paragraph, Wrap},
    Frame, Terminal,
};

// ---------------------------------------------------------------------------
// Config & helpers
// ---------------------------------------------------------------------------

const PASS_CHARSET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789!@%^_+=";

fn random_pass(len: usize) -> String {
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| PASS_CHARSET[rng.gen_range(0..PASS_CHARSET.len())] as char)
        .collect()
}

fn random_suffix(len: usize) -> String {
    let charset = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| charset[rng.gen_range(0..charset.len())] as char)
        .collect()
}

// ---------------------------------------------------------------------------
// RTL (Persian/Arabic) display support
//
// Terminals render text in logical order, so Persian appears reversed and
// with disconnected letters. For DISPLAY ONLY we (1) reshape characters into
// their contextual presentation forms (ar-reshaper) and (2) reorder the line
// into visual order (unicode-bidi). The underlying logical string is kept
// untouched and is what gets passed to wp-cli, so WordPress receives correct
// Unicode regardless of how the terminal shows it.
// ---------------------------------------------------------------------------

fn has_rtl(text: &str) -> bool {
    text.chars().any(|c| {
        matches!(c as u32,
            0x0590..=0x05FF | 0x0600..=0x06FF | 0x0700..=0x074F |
            0x0750..=0x077F | 0x08A0..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF)
    })
}

fn rtl_display(text: &str) -> String {
    if !has_rtl(text) {
        return text.to_string();
    }
    let reshaped = ar_reshaper::ArabicReshaper::default().reshape(text);
    let bidi = unicode_bidi::BidiInfo::new(&reshaped, None);
    if bidi.paragraphs.is_empty() {
        return reshaped;
    }
    let para = &bidi.paragraphs[0];
    bidi.reorder_line(para, para.range.clone()).to_string()
}

/// Run a command, capture stdout+stderr, return (success, combined_output).
fn run(cmd: &str, args: &[&str]) -> (bool, String) {
    match Command::new(cmd).args(args).output() {
        Ok(out) => {
            let mut s = String::from_utf8_lossy(&out.stdout).to_string();
            s.push_str(&String::from_utf8_lossy(&out.stderr));
            (out.status.success(), s)
        }
        Err(e) => (false, format!("failed to spawn {cmd}: {e}")),
    }
}

/// uapi exits 0 even on logical failure; success is `status: 1` in the YAML.
fn uapi(user: &str, module: &str, func: &str, args: &[&str]) -> (bool, String) {
    let mut a: Vec<&str> = vec!["--user", user, module, func];
    a.extend_from_slice(args);
    let (_spawned_ok, out) = run("uapi", &a);
    let ok = out
        .lines()
        .any(|l| l.trim_start().starts_with("status:") && l.trim().ends_with('1'));
    (ok, out)
}

// ---------------------------------------------------------------------------
// Control panels: cPanel & DirectAdmin
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Panel {
    Cpanel,
    DirectAdmin,
}

impl Panel {
    fn name(&self) -> &'static str {
        match self {
            Panel::Cpanel => "cPanel",
            Panel::DirectAdmin => "DirectAdmin",
        }
    }
}

fn detect_cpanel() -> bool {
    Path::new("/var/cpanel/users").is_dir() || Path::new("/usr/local/cpanel").is_dir()
}

fn detect_directadmin() -> bool {
    Path::new("/usr/local/directadmin/data/users").is_dir()
}

fn panel_user_exists(panel: Panel, user: &str) -> bool {
    if user.is_empty() {
        return false;
    }
    match panel {
        Panel::Cpanel => Path::new(&format!("/var/cpanel/users/{user}")).exists(),
        Panel::DirectAdmin => {
            Path::new(&format!("/usr/local/directadmin/data/users/{user}/user.conf")).exists()
        }
    }
}

fn primary_domain(panel: Panel, user: &str) -> Option<String> {
    let (path, key) = match panel {
        Panel::Cpanel => (format!("/var/cpanel/users/{user}"), "DNS="),
        Panel::DirectAdmin => (
            format!("/usr/local/directadmin/data/users/{user}/user.conf"),
            "domain=",
        ),
    };
    let content = fs::read_to_string(path).ok()?;
    content
        .lines()
        .find(|l| l.starts_with(key))
        .map(|l| l[key.len()..].trim().to_string())
        .filter(|s| !s.is_empty())
}

fn default_docroot(panel: Panel, user: &str, domain: &str) -> String {
    match panel {
        Panel::Cpanel => format!("/home/{user}/public_html"),
        Panel::DirectAdmin => format!("/home/{user}/domains/{domain}/public_html"),
    }
}

/// List all domains AND subdomains of an account with their docroots.
/// Returns (domain, docroot, kind) where kind is main/addon/sub/parked.
fn list_domains(panel: Panel, user: &str) -> Vec<(String, String, String)> {
    let mut out: Vec<(String, String, String)> = Vec::new();
    match panel {
        Panel::Cpanel => {
            // /etc/userdatadomains: "domain: user==owner==type==parent==docroot==ip==ssl"
            if let Ok(content) = fs::read_to_string("/etc/userdatadomains") {
                for line in content.lines() {
                    let Some((domain, rest)) = line.split_once(": ") else { continue };
                    let f: Vec<&str> = rest.split("==").collect();
                    if f.len() >= 5 && f[0] == user {
                        let kind = f[2].to_string(); // main, addon, sub, parked
                        if kind == "parked" {
                            continue; // parked domains share another docroot
                        }
                        out.push((domain.trim().to_string(), f[4].to_string(), kind));
                    }
                }
            }
        }
        Panel::DirectAdmin => {
            let base = format!("/usr/local/directadmin/data/users/{user}");
            if let Ok(domains) = fs::read_to_string(format!("{base}/domains.list")) {
                for d in domains.lines().map(str::trim).filter(|d| !d.is_empty()) {
                    let docroot = format!("/home/{user}/domains/{d}/public_html");
                    out.push((d.to_string(), docroot.clone(), "main".into()));
                    if let Ok(subs) = fs::read_to_string(format!("{base}/domains/{d}.subdomains")) {
                        for s in subs.lines().map(str::trim).filter(|s| !s.is_empty()) {
                            out.push((format!("{s}.{d}"), format!("{docroot}/{s}"), "sub".into()));
                        }
                    }
                }
            }
        }
    }
    if out.is_empty() {
        // fallback to the primary domain
        let d = primary_domain(panel, user).unwrap_or_else(|| "example.com".into());
        let docroot = default_docroot(panel, user, &d);
        out.push((d, docroot, "main".into()));
    }
    // main domains first, then addons, then subdomains
    out.sort_by_key(|(d, _, k)| (match k.as_str() { "main" => 0, "addon" => 1, _ => 2 }, d.clone()));
    out
}

/// Read da_admin MySQL credentials from DirectAdmin's mysql.conf.
fn da_mysql_creds() -> Result<(String, String, String), String> {
    let content = fs::read_to_string("/usr/local/directadmin/conf/mysql.conf")
        .map_err(|e| format!("cannot read /usr/local/directadmin/conf/mysql.conf: {e}"))?;
    let get = |key: &str| {
        content
            .lines()
            .find(|l| l.starts_with(key))
            .map(|l| l[key.len()..].trim().to_string())
    };
    let user = get("user=").ok_or("mysql.conf: missing user=")?;
    let pass = get("passwd=").ok_or("mysql.conf: missing passwd=")?;
    let host = get("host=").unwrap_or_else(|| "localhost".into());
    Ok((user, pass, host))
}

/// Run SQL as da_admin via a temporary 600-perm defaults file
/// (never passes the password on the command line).
fn da_sql(sql: &str) -> (bool, String) {
    use std::os::unix::fs::PermissionsExt;
    let (user, pass, host) = match da_mysql_creds() {
        Ok(c) => c,
        Err(e) => return (false, e),
    };
    let path = format!("/tmp/.wp-tui-my-{}.cnf", std::process::id());
    let body = format!("[client]\nuser={user}\npassword=\"{pass}\"\nhost={host}\n");
    if fs::write(&path, body).is_err() {
        return (false, "failed to write temporary MySQL defaults file".into());
    }
    let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    let arg = format!("--defaults-extra-file={path}");
    let (ok, out) = run("mysql", &[&arg, "-e", sql]);
    let _ = fs::remove_file(&path);
    (ok, out)
}

// ---------------------------------------------------------------------------
// Email transfer from a hosting backup (port of mail-transfer.py)
//
// Supports cPanel and DirectAdmin backups in any source→destination
// combination. Steps:
//   1. extract the backup archive (.tar / .tar.gz / .tgz / .gz / .zst / .tar.zst)
//   2. detect the SOURCE panel from the backup layout (homedir/ vs imap/)
//   3. find email accounts for the domain
//   4. create each mailbox on the destination (uapi Email::add_pop, or the
//      DirectAdmin CMD_EMAIL_POP API via `da api-url` rewritten to server IP)
//   5. wipe existing maildir data and copy the backup mail in
//   6. chown user:user (cPanel) or user:mail (DirectAdmin)
//   7. optionally restore original password hashes (shadow / passwd files)
//   8. save new passwords to a root-only file, clean up, log everything
// ---------------------------------------------------------------------------

const MAIL_LOG: &str = "/var/log/email_transfer.log";

fn mail_log(msg: &str) {
    use std::io::Write as _;
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(MAIL_LOG) {
        let _ = writeln!(f, "[{ts}] {msg}");
    }
}

#[derive(Clone)]
struct MailPlan {
    panel_dest: Panel,
    user: String,
    domain: String,
    backup_path: String,
    user_home: String, // e.g. /home/username or /home2/username
    restore_passwords: bool,
}

#[derive(Clone)]
struct MailResult {
    created: Vec<(String, String)>, // (email, password)
    failed: Vec<String>,
    password_file: String,
    restored_passwords: bool,
}

/// Detect the user's home: /home/<user> or /home2/<user> (editable in the UI).
fn detect_user_home(user: &str) -> String {
    for base in ["/home", "/home2"] {
        let p = format!("{base}/{user}");
        if Path::new(&p).is_dir() {
            return p;
        }
    }
    format!("/home/{user}")
}

fn get_server_ip() -> Result<String, String> {
    let (ok, out) = run("hostname", &["-I"]);
    if !ok {
        return Err("failed to detect server IP (hostname -I)".into());
    }
    out.split_whitespace()
        .next()
        .map(|s| s.to_string())
        .ok_or_else(|| "hostname -I returned no addresses".into())
}

/// Mailbox password matching the script's policy: 12 chars, guaranteed
/// lower + upper + digit + symbol from "_-!^*".
fn random_mail_pass() -> String {
    let lower = b"abcdefghijklmnopqrstuvwxyz";
    let upper = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let digits = b"0123456789";
    let symbols = b"_-!^*";
    let mut rng = rand::thread_rng();
    let pick = |set: &[u8], rng: &mut rand::rngs::ThreadRng| set[rng.gen_range(0..set.len())] as char;
    let mut chars: Vec<char> = vec![
        pick(lower, &mut rng),
        pick(upper, &mut rng),
        pick(digits, &mut rng),
        pick(symbols, &mut rng),
    ];
    let all: Vec<u8> = [lower.as_slice(), upper, digits, symbols].concat();
    for _ in 0..8 {
        chars.push(pick(&all, &mut rng));
    }
    // shuffle
    for i in (1..chars.len()).rev() {
        chars.swap(i, rng.gen_range(0..=i));
    }
    chars.into_iter().collect()
}

/// Extract the backup archive with progress reporting through the channel.
fn extract_backup(path: &str, dest: &str, tx: &Sender<Progress>) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|e| format!("cannot create {dest}: {e}"))?;
    let file = fs::File::open(path).map_err(|e| format!("cannot open {path}: {e}"))?;

    fn unpack<R: io::Read>(reader: R, dest: &str, tx: &Sender<Progress>) -> Result<(), String> {
        let mut archive = tar::Archive::new(reader);
        let mut count = 0usize;
        for entry in archive.entries().map_err(|e| format!("bad archive: {e}"))? {
            let mut entry = entry.map_err(|e| format!("bad archive entry: {e}"))?;
            entry.unpack_in(dest).map_err(|e| format!("extract failed: {e}"))?;
            count += 1;
            if count % 100 == 0 {
                let _ = tx.send(Progress::Step(5, format!("Extracting backup… {count} files")));
            }
        }
        let _ = tx.send(Progress::StepDone(format!("Backup extracted ({count} files)")));
        Ok(())
    }

    if path.ends_with(".tar.zst") || path.ends_with(".zst") {
        let dec = zstd::stream::read::Decoder::new(file)
            .map_err(|e| format!("zstd init failed: {e}"))?;
        unpack(dec, dest, tx)
    } else if path.ends_with(".tar.gz") || path.ends_with(".tgz") || path.ends_with(".gz") {
        unpack(flate2::read::GzDecoder::new(file), dest, tx)
    } else if path.ends_with(".tar") {
        unpack(file, dest, tx)
    } else {
        Err("Unsupported format. Supported: .tar, .tar.gz, .tgz, .gz, .zst, .tar.zst".into())
    }
}

/// If extraction produced a single top-level directory, descend into it.
fn descend_single_dir(dir: &str) -> String {
    if let Ok(entries) = fs::read_dir(dir) {
        let entries: Vec<_> = entries.flatten().collect();
        if entries.len() == 1 && entries[0].path().is_dir() {
            return entries[0].path().to_string_lossy().to_string();
        }
    }
    dir.to_string()
}

/// Detect the SOURCE panel from the backup layout: a `homedir` directory
/// means a cPanel backup, an `imap` directory means DirectAdmin.
fn detect_source_panel(root: &str) -> Option<Panel> {
    fn search(dir: &Path, depth: u8) -> Option<Panel> {
        if depth > 4 {
            return None;
        }
        let entries = fs::read_dir(dir).ok()?;
        let mut subdirs = Vec::new();
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                match e.file_name().to_str() {
                    Some("homedir") => return Some(Panel::Cpanel),
                    Some("imap") => return Some(Panel::DirectAdmin),
                    _ => subdirs.push(p),
                }
            }
        }
        for s in subdirs {
            if let Some(p) = search(&s, depth + 1) {
                return Some(p);
            }
        }
        None
    }
    search(Path::new(root), 0)
}

fn backup_mail_root(extract_root: &str, source: Panel, domain: &str) -> String {
    match source {
        Panel::Cpanel => format!("{extract_root}/homedir/mail/{domain}"),
        Panel::DirectAdmin => format!("{extract_root}/imap/{domain}"),
    }
}

fn find_email_accounts(extract_root: &str, source: Panel, domain: &str) -> Vec<String> {
    let base = backup_mail_root(extract_root, source, domain);
    let mut accounts = Vec::new();
    if let Ok(entries) = fs::read_dir(&base) {
        for e in entries.flatten() {
            if e.path().is_dir() {
                if let Some(name) = e.file_name().to_str() {
                    accounts.push(name.to_string());
                }
            }
        }
    }
    accounts.sort();
    accounts
}

fn source_maildir(extract_root: &str, source: Panel, domain: &str, account: &str) -> String {
    match source {
        Panel::Cpanel => format!("{extract_root}/homedir/mail/{domain}/{account}"),
        Panel::DirectAdmin => format!("{extract_root}/imap/{domain}/{account}/Maildir"),
    }
}

fn dest_maildir(user_home: &str, dest: Panel, domain: &str, account: &str) -> String {
    match dest {
        Panel::Cpanel => format!("{user_home}/mail/{domain}/{account}"),
        Panel::DirectAdmin => format!("{user_home}/imap/{domain}/{account}/Maildir"),
    }
}

/// Create a mailbox on the destination panel. Returns Ok(()) or the error text.
fn create_mailbox(p: &MailPlan, account: &str, password: &str, server_ip: &str) -> Result<(), String> {
    match p.panel_dest {
        Panel::Cpanel => {
            let (ok, out) = uapi(&p.user, "Email", "add_pop", &[
                &format!("email={account}"),
                &format!("password={password}"),
                "quota=10000",
                &format!("domain={}", p.domain),
                "skip_update_db=1",
            ]);
            if ok { Ok(()) } else { Err(format!("uapi Email::add_pop failed: {}", out.lines().last().unwrap_or(""))) }
        }
        Panel::DirectAdmin => {
            // `da api-url --user X` returns e.g. https://user:token@hostname:2222
            let (ok, raw) = run("da", &["api-url", "--user", &p.user]);
            let raw = raw.trim();
            if !ok || !(raw.starts_with("https://") || raw.starts_with("http://")) {
                return Err(format!("da api-url failed: {raw}"));
            }
            // rewrite host part to the server IP, port 2222 (as the script does)
            let (creds, _host) = raw
                .rsplit_once('@')
                .ok_or("invalid API URL format (no credentials part)")?;
            let api_url = format!("{creds}@{server_ip}:2222");
            let payload = format!(
                "{{\"user\":\"{account}\",\"domain\":\"{}\",\"passwd2\":\"{password}\",\"passwd\":\"{password}\",\"quota\":\"10000\",\"json\":\"yes\",\"action\":\"create\"}}",
                p.domain
            );
            let (ok, out) = run("curl", &[
                "--insecure", "--silent", "--write-out", "\n%{http_code}",
                "--data", &payload,
                &format!("{api_url}/CMD_EMAIL_POP?json=yes"),
            ]);
            let status = out.lines().last().unwrap_or("");
            let body: String = out.lines().rev().skip(1).collect::<Vec<_>>().into_iter().rev().collect();
            if ok && status == "200" && !body.contains("\"error\":\"1\"") {
                Ok(())
            } else {
                Err(format!("DirectAdmin API returned {status}: {}", body.chars().take(200).collect::<String>()))
            }
        }
    }
}

/// Wipe existing maildir at the destination, then copy the backup mail in
/// (cp -a preserves permissions, timestamps and dotfiles).
fn transfer_mail_data(p: &MailPlan, source: Panel, extract_root: &str, account: &str) -> Result<(), String> {
    let src = source_maildir(extract_root, source, &p.domain, account);
    let dst = dest_maildir(&p.user_home, p.panel_dest, &p.domain, account);
    if !Path::new(&src).exists() {
        return Err(format!("no mail data in backup for {account}"));
    }
    if Path::new(&dst).exists() {
        fs::remove_dir_all(&dst).map_err(|e| format!("cannot remove existing {dst}: {e}"))?;
        mail_log(&format!("deleted existing data for {account}@{}", p.domain));
    }
    if let Some(parent) = Path::new(&dst).parent() {
        fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let (ok, out) = run("cp", &["-a", &src, &dst]);
    if !ok {
        return Err(format!("copy failed: {}", out.lines().last().unwrap_or("")));
    }
    mail_log(&format!("transferred backup data for {account}@{}", p.domain));
    Ok(())
}

fn fix_mail_ownership(p: &MailPlan) {
    let (base, owner) = match p.panel_dest {
        Panel::Cpanel => (format!("{}/mail/{}", p.user_home, p.domain), format!("{0}:{0}", p.user)),
        Panel::DirectAdmin => (format!("{}/imap/{}", p.user_home, p.domain), format!("{}:mail", p.user)),
    };
    let _ = run("chown", &["-R", &owner, &base]);
    mail_log(&format!("ownership updated for {base} to {owner}"));
}

/// Restore original password hashes from the backup into the destination
/// password file, updating only accounts that exist on both sides.
fn restore_old_passwords(p: &MailPlan, source: Panel, extract_root: &str) -> Result<usize, String> {
    let source_file = match source {
        Panel::Cpanel => format!("{extract_root}/homedir/etc/{}/shadow", p.domain),
        Panel::DirectAdmin => format!("{extract_root}/backup/{}/email/passwd", p.domain),
    };
    let dest_file = match p.panel_dest {
        Panel::Cpanel => format!("{}/etc/{}/shadow", p.user_home, p.domain),
        Panel::DirectAdmin => format!("/etc/virtual/{}/passwd", p.domain),
    };
    let src = fs::read_to_string(&source_file)
        .map_err(|_| format!("source password file not found: {source_file}"))?;
    let mut hashes = std::collections::HashMap::new();
    for line in src.lines() {
        let mut parts = line.splitn(3, ':');
        if let (Some(user), Some(hash)) = (parts.next(), parts.next()) {
            hashes.insert(user.to_string(), hash.to_string());
        }
    }
    let dst = fs::read_to_string(&dest_file)
        .map_err(|_| format!("destination password file not found: {dest_file}"))?;
    let mut updated = 0usize;
    let mut out_lines = Vec::new();
    for line in dst.lines() {
        let parts: Vec<&str> = line.split(':').collect();
        if parts.len() >= 2 {
            if let Some(hash) = hashes.get(parts[0]) {
                let mut new_parts: Vec<String> = parts.iter().map(|s| s.to_string()).collect();
                new_parts[1] = hash.clone();
                out_lines.push(new_parts.join(":"));
                updated += 1;
                mail_log(&format!("password restored for {}@{}", parts[0], p.domain));
                continue;
            }
        }
        out_lines.push(line.to_string());
    }
    fs::write(&dest_file, out_lines.join("\n") + "\n")
        .map_err(|e| format!("cannot write {dest_file}: {e}"))?;
    Ok(updated)
}

/// Background worker for the whole mail transfer.
fn spawn_mail_transfer(plan: &MailPlan, tx: Sender<Progress>) {
    let p = plan.clone();
    thread::spawn(move || {
        macro_rules! fatal {
            ($msg:expr) => {{
                mail_log(&format!("FATAL: {}", $msg));
                let _ = tx.send(Progress::Error($msg.to_string(), String::new()));
                return;
            }};
        }

        let extract_base = format!("{}/mail-transfer/{}", p.user_home, p.user);

        // 1. extract
        let _ = tx.send(Progress::Step(5, "Extracting backup…".into()));
        if let Err(e) = extract_backup(&p.backup_path, &extract_base, &tx) {
            fatal!(e);
        }
        let extract_root = descend_single_dir(&extract_base);

        // 2. detect source panel
        let _ = tx.send(Progress::Step(30, "Detecting source control panel…".into()));
        let source = match detect_source_panel(&extract_root) {
            Some(s) => s,
            None => fatal!("Could not detect source panel in backup (no homedir/ or imap/ directory)"),
        };
        let _ = tx.send(Progress::StepDone(format!(
            "Source: {} backup → destination: {}", source.name(), p.panel_dest.name()
        )));
        mail_log(&format!("source={} dest={} user={} domain={}", source.name(), p.panel_dest.name(), p.user, p.domain));

        // 3. find accounts
        let _ = tx.send(Progress::Step(35, "Finding email accounts…".into()));
        let accounts = find_email_accounts(&extract_root, source, &p.domain);
        if accounts.is_empty() {
            let _ = fs::remove_dir_all(&extract_base);
            fatal!(format!("No email accounts found for domain {} in the backup", p.domain));
        }
        let _ = tx.send(Progress::StepDone(format!("Found {} account(s)", accounts.len())));

        let server_ip = match get_server_ip() {
            Ok(ip) => ip,
            Err(e) => fatal!(e),
        };

        // 4-5. create mailboxes and transfer data
        let mut created: Vec<(String, String)> = Vec::new();
        let mut failed: Vec<String> = Vec::new();
        let n = accounts.len();
        for (i, account) in accounts.iter().enumerate() {
            let pct = 40 + ((i as u32 * 40) / n as u32) as u16;
            let _ = tx.send(Progress::Step(pct, format!("Creating {account}@{} ({}/{n})", p.domain, i + 1)));
            let password = random_mail_pass();
            match create_mailbox(&p, account, &password, &server_ip) {
                Ok(()) => {
                    mail_log(&format!("created mailbox {account}@{}", p.domain));
                    match transfer_mail_data(&p, source, &extract_root, account) {
                        Ok(()) => {
                            created.push((format!("{account}@{}", p.domain), password));
                            let _ = tx.send(Progress::StepDone(format!("{account}@{} created + mail copied", p.domain)));
                        }
                        Err(e) => {
                            mail_log(&format!("data transfer failed for {account}@{}: {e}", p.domain));
                            failed.push(format!("{account} (data: {e})"));
                            let _ = tx.send(Progress::StepDone(format!("{account}@{} created, data copy FAILED", p.domain)));
                        }
                    }
                }
                Err(e) => {
                    mail_log(&format!("mailbox creation failed for {account}@{}: {e}", p.domain));
                    failed.push(format!("{account} ({e})"));
                    let _ = tx.send(Progress::StepDone(format!("{account}@{} FAILED", p.domain)));
                }
            }
        }

        // 6. ownership
        let _ = tx.send(Progress::Step(85, "Fixing mail ownership…".into()));
        fix_mail_ownership(&p);

        // 7. optional password restore
        let mut restored = false;
        if p.restore_passwords {
            let _ = tx.send(Progress::Step(90, "Restoring original passwords…".into()));
            match restore_old_passwords(&p, source, &extract_root) {
                Ok(nr) => {
                    restored = true;
                    let _ = tx.send(Progress::StepDone(format!("Restored original password hashes for {nr} account(s)")));
                }
                Err(e) => {
                    mail_log(&format!("password restore skipped: {e}"));
                    let _ = tx.send(Progress::StepDone(format!("Password restore skipped: {e}")));
                }
            }
        }

        // 8. save new passwords (root-only), clean up
        let _ = tx.send(Progress::Step(95, "Saving passwords and cleaning up…".into()));
        let password_file = format!("/root/email-passwords-{}-{}.txt", p.user, p.domain);
        {
            use std::os::unix::fs::PermissionsExt;
            let mut body = String::from("Email Account\tPassword\n============================\n");
            for (email, pass) in &created {
                body.push_str(&format!("{email}\t{pass}\n"));
            }
            if p.restore_passwords && restored {
                body.push_str("\nNote: original password hashes were restored; the passwords above\nonly apply to accounts not present in the original password file.\n");
            }
            let _ = fs::write(&password_file, body);
            let _ = fs::set_permissions(&password_file, fs::Permissions::from_mode(0o600));
        }
        let _ = fs::remove_dir_all(format!("{}/mail-transfer", p.user_home));
        mail_log(&format!(
            "completed for {} on {}: {} created, {} failed", p.user, p.domain, created.len(), failed.len()
        ));
        mail_log(&"=".repeat(80));

        let _ = tx.send(Progress::Step(100, "Done".into()));
        let _ = tx.send(Progress::MailDone(MailResult {
            created,
            failed,
            password_file,
            restored_passwords: restored,
        }));
    });
}

// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Wizard state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum Screen {
    Welcome,
    MainMenu,
    PanelSelect,
    Username,
    DomainSelect,
    SiteDetails,
    AdminDetails,
    Confirm,
    MailDetails,
    MailConfirm,
    Installing,
    Success,
    MailSuccess,
    Failed,
}

#[derive(Clone, Copy, PartialEq)]
enum Task {
    InstallWp,
    MailTransfer,
}

struct TextField {
    label: String,
    value: String,
    masked: bool,
    hint: &'static str,
}

impl TextField {
    fn new(label: impl Into<String>, value: String, masked: bool, hint: &'static str) -> Self {
        Self { label: label.into(), value, masked, hint }
    }
    fn display(&self) -> String {
        if self.masked {
            "•".repeat(self.value.chars().count())
        } else {
            self.value.clone()
        }
    }
}

#[derive(Clone)]
enum Progress {
    Step(u16, String),     // percent, label
    StepDone(String),      // completed step label (for the log list)
    Finished,
    MailDone(MailResult),
    Error(String, String), // message, log tail
}

struct InstallPlan {
    panel: Panel,
    cpuser: String,
    site_url: String,
    docroot: String,
    title: String,
    admin_user: String,
    admin_email: String,
    admin_pass: String,
    db_name: String,
    db_user: String,
    db_pass: String,
}

struct App {
    screen: Screen,
    task: Task,
    menu_choice: usize,
    panel: Panel,
    panel_choice: usize,
    panel_error: Option<String>,
    // mail transfer step
    mail_fields: Vec<TextField>,
    mail_error: Option<String>,
    mail_plan: Option<MailPlan>,
    mail_result: Option<MailResult>,
    // domain selection (WordPress task)
    domains: Vec<(String, String, String)>,
    domain_choice: usize,
    // username step
    username_field: TextField,
    username_error: Option<String>,
    // site step
    site_fields: Vec<TextField>,
    site_error: Option<String>,
    // admin step
    admin_fields: Vec<TextField>,
    admin_error: Option<String>,
    focused: usize,
    // derived
    plan: Option<InstallPlan>,
    // installing
    progress_pct: u16,
    progress_label: String,
    step_started: Option<Instant>,
    done_steps: Vec<String>,
    rx: Option<Receiver<Progress>>,
    // result
    fail_message: String,
    fail_log: String,
    credentials_saved: Option<String>,
    should_quit: bool,
}

impl App {
    fn new() -> Self {
        // Pre-select whichever panel is detected; DirectAdmin if both.
        let panel = if detect_directadmin() && !detect_cpanel() {
            Panel::DirectAdmin
        } else {
            Panel::Cpanel
        };
        Self {
            screen: Screen::Welcome,
            task: Task::InstallWp,
            menu_choice: 0,
            panel,
            mail_fields: vec![],
            mail_error: None,
            mail_plan: None,
            mail_result: None,
            domains: vec![],
            domain_choice: 0,
            panel_choice: if panel == Panel::Cpanel { 0 } else { 1 },
            panel_error: None,
            username_field: TextField::new("Account username", String::new(), false, "e.g. mysite1"),
            username_error: None,
            site_fields: vec![],
            site_error: None,
            admin_fields: vec![],
            admin_error: None,
            focused: 0,
            plan: None,
            progress_pct: 0,
            progress_label: String::new(),
            step_started: None,
            done_steps: vec![],
            rx: None,
            fail_message: String::new(),
            fail_log: String::new(),
            credentials_saved: None,
            should_quit: false,
        }
    }

    fn build_site_fields(&mut self) {
        let (domain, docroot, _) = self.domains
            .get(self.domain_choice)
            .cloned()
            .unwrap_or_else(|| {
                let user = self.username_field.value.trim().to_string();
                let d = primary_domain(self.panel, &user).unwrap_or_else(|| "example.com".into());
                let dr = default_docroot(self.panel, &user, &d);
                (d, dr, "main".into())
            });
        self.site_fields = vec![
            TextField::new("Site URL", format!("https://{domain}"), false, ""),
            TextField::new("Document root", docroot, false, ""),
            TextField::new("Site title", "سایت من".into(), false, ""),
        ];
        self.focused = 0;
    }

    fn build_admin_fields(&mut self) {
        let user = self.username_field.value.trim().to_string();
        let domain = primary_domain(self.panel, &user).unwrap_or_else(|| "example.com".into());
        self.admin_fields = vec![
            TextField::new("Admin username", "admin".into(), false, ""),
            TextField::new("Admin email", format!("admin@{domain}"), false, ""),
            TextField::new("Admin password", String::new(), true, "leave empty to auto-generate"),
        ];
        self.focused = 0;
    }

    fn build_mail_fields(&mut self) {
        let user = self.username_field.value.trim().to_string();
        let domain = primary_domain(self.panel, &user).unwrap_or_default();
        self.mail_fields = vec![
            TextField::new("Domain", domain, false, "e.g. example.com"),
            TextField::new("Backup file path", String::new(), false, "/root/backup.tar.gz (.tar/.gz/.zst)"),
            TextField::new("User home", detect_user_home(&user), false, ""),
            TextField::new("Restore old passwords", "no".into(), false, "yes / no"),
        ];
        self.focused = 0;
    }

    fn build_mail_plan(&mut self) {
        self.mail_plan = Some(MailPlan {
            panel_dest: self.panel,
            user: self.username_field.value.trim().to_string(),
            domain: self.mail_fields[0].value.trim().to_string(),
            backup_path: self.mail_fields[1].value.trim().to_string(),
            user_home: self.mail_fields[2].value.trim().trim_end_matches('/').to_string(),
            restore_passwords: self.mail_fields[3].value.trim().eq_ignore_ascii_case("yes"),
        });
    }

    fn build_plan(&mut self) {
        let cpuser = self.username_field.value.trim().to_string();
        let suffix = format!("wp{}", random_suffix(4));
        let admin_pass = if self.admin_fields[2].value.is_empty() {
            random_pass(24)
        } else {
            self.admin_fields[2].value.clone()
        };
        self.plan = Some(InstallPlan {
            panel: self.panel,
            db_name: format!("{cpuser}_{suffix}"),
            db_user: format!("{cpuser}_{suffix}"),
            db_pass: random_pass(24),
            site_url: self.site_fields[0].value.trim().to_string(),
            docroot: self.site_fields[1].value.trim().to_string(),
            title: self.site_fields[2].value.trim().to_string(),
            admin_user: self.admin_fields[0].value.trim().to_string(),
            admin_email: self.admin_fields[1].value.trim().to_string(),
            admin_pass,
            cpuser,
        });
    }
}

// ---------------------------------------------------------------------------
// Install worker (background thread)
// ---------------------------------------------------------------------------

fn spawn_installer(plan: &InstallPlan, tx: Sender<Progress>) {
    let p = InstallPlan {
        panel: plan.panel,
        cpuser: plan.cpuser.clone(),
        site_url: plan.site_url.clone(),
        docroot: plan.docroot.clone(),
        title: plan.title.clone(),
        admin_user: plan.admin_user.clone(),
        admin_email: plan.admin_email.clone(),
        admin_pass: plan.admin_pass.clone(),
        db_name: plan.db_name.clone(),
        db_user: plan.db_user.clone(),
        db_pass: plan.db_pass.clone(),
    };

    thread::spawn(move || {
        let mut created_db = false;
        let mut created_user = false;
        let mut downloaded = false;

        // --- panel-specific database operations ---
        let db_create = |p: &InstallPlan| -> (bool, String) {
            match p.panel {
                Panel::Cpanel => uapi(&p.cpuser, "Mysql", "create_database", &[&format!("name={}", p.db_name)]),
                Panel::DirectAdmin => da_sql(&format!("CREATE DATABASE `{}`;", p.db_name)),
            }
        };
        let db_user_create = |p: &InstallPlan| -> (bool, String) {
            match p.panel {
                Panel::Cpanel => uapi(&p.cpuser, "Mysql", "create_user",
                    &[&format!("name={}", p.db_user), &format!("password={}", p.db_pass)]),
                Panel::DirectAdmin => da_sql(&format!(
                    "CREATE USER '{}'@'localhost' IDENTIFIED BY '{}';",
                    p.db_user, p.db_pass
                )),
            }
        };
        let db_grant = |p: &InstallPlan| -> (bool, String) {
            match p.panel {
                Panel::Cpanel => uapi(&p.cpuser, "Mysql", "set_privileges_on_database", &[
                    &format!("user={}", p.db_user),
                    &format!("database={}", p.db_name),
                    "privileges=ALL",
                ]),
                Panel::DirectAdmin => da_sql(&format!(
                    "GRANT ALL PRIVILEGES ON `{}`.* TO '{}'@'localhost'; FLUSH PRIVILEGES;",
                    p.db_name, p.db_user
                )),
            }
        };

        let rollback = |created_db: bool, created_user: bool, downloaded: bool| {
            if created_user {
                match p.panel {
                    Panel::Cpanel => {
                        let _ = uapi(&p.cpuser, "Mysql", "delete_user", &[&format!("name={}", p.db_user)]);
                    }
                    Panel::DirectAdmin => {
                        let _ = da_sql(&format!("DROP USER IF EXISTS '{}'@'localhost';", p.db_user));
                    }
                }
            }
            if created_db {
                match p.panel {
                    Panel::Cpanel => {
                        let _ = uapi(&p.cpuser, "Mysql", "delete_database", &[&format!("name={}", p.db_name)]);
                    }
                    Panel::DirectAdmin => {
                        let _ = da_sql(&format!("DROP DATABASE IF EXISTS `{}`;", p.db_name));
                    }
                }
            }
            if downloaded {
                for entry in [
                    "wp-admin", "wp-includes", "wp-config.php", "wp-config-sample.php",
                    "index.php", "xmlrpc.php", "license.txt", "readme.html",
                    "wp-activate.php", "wp-blog-header.php", "wp-comments-post.php",
                    "wp-cron.php", "wp-links-opml.php", "wp-load.php", "wp-login.php",
                    "wp-mail.php", "wp-settings.php", "wp-signup.php", "wp-trackback.php",
                ] {
                    let path = format!("{}/{}", p.docroot, entry);
                    let _ = fs::remove_dir_all(&path);
                    let _ = fs::remove_file(&path);
                }
                let _ = fs::remove_dir_all(format!("{}/wp-content", p.docroot));
            }
        };

        macro_rules! fail {
            ($msg:expr, $log:expr) => {{
                rollback(created_db, created_user, downloaded);
                let tail: String = $log.lines().rev().take(10).collect::<Vec<_>>()
                    .into_iter().rev().collect::<Vec<_>>().join("\n");
                let _ = tx.send(Progress::Error($msg.to_string(), tail));
                return;
            }};
        }

        // 1. create database
        let _ = tx.send(Progress::Step(5, format!("Creating database {} ({})", p.db_name, p.panel.name())));
        let (ok, out) = db_create(&p);
        if !ok { fail!("Failed to create database", out); }
        created_db = true;
        let _ = tx.send(Progress::StepDone(format!("Database {} created", p.db_name)));

        // 2. create db user
        let _ = tx.send(Progress::Step(15, format!("Creating database user {}", p.db_user)));
        let (ok, out) = db_user_create(&p);
        if !ok { fail!("Failed to create database user", out); }
        created_user = true;
        let _ = tx.send(Progress::StepDone(format!("DB user {} created", p.db_user)));

        // 3. grant privileges
        let _ = tx.send(Progress::Step(25, "Granting privileges".into()));
        let (ok, out) = db_grant(&p);
        if !ok { fail!("Failed to grant privileges", out); }
        let _ = tx.send(Progress::StepDone("Privileges granted".into()));

        // 4. download wordpress — first remove control-panel placeholder pages
        for ph in ["index.html", "index.htm", "default.html", "index.php.bak"] {
            let p_file = format!("{}/{}", p.docroot, ph);
            if Path::new(&p_file).exists() {
                let _ = fs::remove_file(&p_file);
                let _ = tx.send(Progress::StepDone(format!("Removed placeholder {ph}")));
            }
        }
        let _ = tx.send(Progress::Step(35, "Downloading WordPress (fa_IR)…".into()));
        let dl_start = Instant::now();
        let (ok, out) = run("wp", &[
            "core", "download", "--locale=fa_IR",
            &format!("--path={}", p.docroot), "--allow-root",
        ]);
        if !ok { fail!("Failed to download WordPress", out); }
        downloaded = true;
        let dl_secs = dl_start.elapsed().as_secs_f32();
        let _ = tx.send(Progress::StepDone(format!("WordPress downloaded (fa_IR) in {dl_secs:.1}s")));

        // 5. wp-config
        let _ = tx.send(Progress::Step(65, "Creating wp-config.php".into()));
        let (ok, out) = run("wp", &[
            "config", "create",
            &format!("--dbname={}", p.db_name),
            &format!("--dbuser={}", p.db_user),
            &format!("--dbpass={}", p.db_pass),
            "--dbhost=localhost",
            &format!("--path={}", p.docroot), "--allow-root",
        ]);
        if !ok { fail!("Failed to create wp-config.php", out); }
        let _ = tx.send(Progress::StepDone("wp-config.php created".into()));

        // 6. core install
        let _ = tx.send(Progress::Step(75, "Running WordPress installation".into()));
        let (ok, out) = run("wp", &[
            "core", "install",
            &format!("--url={}", p.site_url),
            &format!("--title={}", p.title),
            &format!("--admin_user={}", p.admin_user),
            &format!("--admin_password={}", p.admin_pass),
            &format!("--admin_email={}", p.admin_email),
            "--skip-email",
            &format!("--path={}", p.docroot), "--allow-root",
        ]);
        if !ok { fail!("WordPress core install failed", out); }
        let _ = tx.send(Progress::StepDone("WordPress installed".into()));

        // 7. ownership & permissions
        let _ = tx.send(Progress::Step(90, "Fixing ownership and permissions".into()));
        let owner = format!("{0}:{0}", p.cpuser);
        let (ok, out) = run("chown", &["-R", &owner, &p.docroot]);
        if !ok { fail!("chown failed", out); }
        let _ = run("find", &[&p.docroot, "-type", "d", "-exec", "chmod", "755", "{}", "+"]);
        let _ = run("find", &[&p.docroot, "-type", "f", "-exec", "chmod", "644", "{}", "+"]);
        let _ = run("chmod", &["600", &format!("{}/wp-config.php", p.docroot)]);
        let _ = tx.send(Progress::StepDone(format!("Ownership set to {}", p.cpuser)));

        let _ = tx.send(Progress::Step(100, "Done".into()));
        let _ = tx.send(Progress::Finished);
    });
}

// ---------------------------------------------------------------------------
// Validation between screens
// ---------------------------------------------------------------------------

fn validate_username(app: &mut App) -> bool {
    let user = app.username_field.value.trim();
    if user.is_empty() {
        app.username_error = Some("Username cannot be empty.".into());
        return false;
    }
    if !panel_user_exists(app.panel, user) {
        app.username_error = Some(format!(
            "{} account '{user}' does not exist on this server.",
            app.panel.name()
        ));
        return false;
    }
    // task-specific tooling check
    if app.task == Task::InstallWp {
        let (ok, _) = run("sh", &["-c", "command -v wp"]);
        if !ok {
            app.username_error = Some("wp-cli not found. Install it first: https://wp-cli.org".into());
            return false;
        }
    }
    // panel-specific tooling check (MySQL access is only needed for WordPress)
    match app.panel {
        Panel::Cpanel => {
            let (ok, _) = run("sh", &["-c", "command -v uapi"]);
            if !ok {
                app.username_error = Some("uapi not found — is cPanel installed?".into());
                return false;
            }
        }
        Panel::DirectAdmin => {
            if app.task == Task::InstallWp {
                let (ok, _) = run("sh", &["-c", "command -v mysql"]);
                if !ok {
                    app.username_error = Some("mysql client not found in PATH.".into());
                    return false;
                }
                if let Err(e) = da_mysql_creds() {
                    app.username_error = Some(e);
                    return false;
                }
            }
        }
    }
    app.username_error = None;
    true
}

fn validate_site(app: &mut App) -> bool {
    let docroot = app.site_fields[1].value.trim().to_string();
    if !Path::new(&docroot).is_dir() {
        app.site_error = Some(format!("Document root '{docroot}' does not exist."));
        return false;
    }
    if Path::new(&format!("{docroot}/wp-config.php")).exists() {
        app.site_error = Some("Docroot already contains a wp-config.php — aborting to avoid overwrite.".into());
        return false;
    }
    let (installed, _) = run("wp", &["core", "is-installed", &format!("--path={docroot}"), "--allow-root"]);
    if installed {
        app.site_error = Some("WordPress is already installed in this docroot.".into());
        return false;
    }
    if app.site_fields[0].value.trim().is_empty() || app.site_fields[2].value.trim().is_empty() {
        app.site_error = Some("Site URL and title cannot be empty.".into());
        return false;
    }
    app.site_error = None;
    true
}

fn validate_admin(app: &mut App) -> bool {
    if app.admin_fields[0].value.trim().is_empty() {
        app.admin_error = Some("Admin username cannot be empty.".into());
        return false;
    }
    let email = app.admin_fields[1].value.trim();
    if !email.contains('@') || !email.contains('.') {
        app.admin_error = Some("Admin email does not look valid.".into());
        return false;
    }
    app.admin_error = None;
    true
}

fn validate_mail(app: &mut App) -> bool {
    let domain = app.mail_fields[0].value.trim();
    if domain.is_empty() || !domain.contains('.') {
        app.mail_error = Some("Domain does not look valid.".into());
        return false;
    }
    let backup = app.mail_fields[1].value.trim();
    if !Path::new(backup).is_file() {
        app.mail_error = Some(format!("Backup file '{backup}' not found."));
        return false;
    }
    let supported = [".tar", ".tar.gz", ".tgz", ".gz", ".zst", ".tar.zst"];
    if !supported.iter().any(|ext| backup.ends_with(ext)) {
        app.mail_error = Some("Unsupported format. Use .tar, .tar.gz, .tgz, .gz, .zst or .tar.zst".into());
        return false;
    }
    let home = app.mail_fields[2].value.trim();
    if !Path::new(home).is_dir() {
        app.mail_error = Some(format!("User home '{home}' does not exist."));
        return false;
    }
    let restore = app.mail_fields[3].value.trim().to_lowercase();
    if restore != "yes" && restore != "no" {
        app.mail_error = Some("Restore old passwords must be 'yes' or 'no'.".into());
        return false;
    }
    app.mail_error = None;
    true
}

// ---------------------------------------------------------------------------
// UI rendering — csvlens-inspired: full-screen, minimal chrome, bottom status
// bar with context on the left and key hints on the right, row-highlight
// selection instead of bordered input boxes.
// ---------------------------------------------------------------------------

const SEL_BG: Color = Color::Indexed(238); // subtle dark-gray row highlight
const DIM: Color = Color::DarkGray;
const ACCENT: Color = Color::Cyan;
const OK_COLOR: Color = Color::Green;
const ERR_COLOR: Color = Color::Red;

/// Header line at the top, like csvlens' column header row.
fn header(f: &mut Frame, area: Rect, title: &str) {
    let line = Line::from(vec![
        Span::styled("wp-installer", Style::default().add_modifier(Modifier::BOLD)),
        Span::styled(format!("  {title}"), Style::default().fg(DIM)),
    ]);
    f.render_widget(Paragraph::new(line), area);
}

/// Bottom status bar, like csvlens: reversed style, context left, keys right.
fn status_bar(f: &mut Frame, area: Rect, left: &str, right: &str) {
    let w = area.width as usize;
    let left = format!(" {left}");
    let right = format!("{right} ");
    let pad = w.saturating_sub(left.chars().count() + right.chars().count());
    let text = format!("{left}{}{right}", " ".repeat(pad));
    f.render_widget(
        Paragraph::new(text).style(Style::default().add_modifier(Modifier::REVERSED)),
        area,
    );
}

/// Standard screen scaffold: 1-line header, content, 1-line status bar.
fn scaffold(f: &mut Frame, title: &str, status_left: &str, status_right: &str) -> Rect {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1), // spacer
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(f.size());
    header(f, rows[0], title);
    status_bar(f, rows[3], status_left, status_right);
    // content area with a small left margin
    let content = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(2), Constraint::Min(1)])
        .split(rows[2]);
    content[1]
}

/// Render fields as table-like rows: `Label          Value`, with the focused
/// row highlighted csvlens-style (background highlight, no boxes).
fn draw_field_rows(
    f: &mut Frame,
    area: Rect,
    fields: &[TextField],
    focused: Option<usize>,
    error: &Option<String>,
) {
    let label_w = fields.iter().map(|x| x.label.chars().count()).max().unwrap_or(0) + 3;
    let mut lines: Vec<Line> = Vec::new();
    for (i, field) in fields.iter().enumerate() {
        let is_focused = focused == Some(i);
        let mut value = rtl_display(&field.display());
        if is_focused {
            value.push('█');
        }
        let value_span = if field.value.is_empty() && !is_focused && !field.hint.is_empty() {
            Span::styled(field.hint.to_string(), Style::default().fg(DIM))
        } else {
            Span::raw(value)
        };
        let row_style = if is_focused {
            Style::default().bg(SEL_BG).add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };
        lines.push(
            Line::from(vec![
                Span::styled(
                    format!("{:<label_w$}", field.label),
                    if is_focused {
                        Style::default().fg(ACCENT)
                    } else {
                        Style::default().fg(DIM)
                    },
                ),
                value_span,
            ])
            .style(row_style),
        );
        lines.push(Line::from(""));
    }
    if let Some(err) = error {
        lines.push(Line::from(Span::styled(
            err.clone(),
            Style::default().fg(ERR_COLOR).add_modifier(Modifier::BOLD),
        )));
    }
    f.render_widget(Paragraph::new(lines), area);
}

/// Key/value rows for confirm & success screens.
fn kv_line(k: &str, v: &str, width: usize, highlight: bool) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{k:<width$}"), Style::default().fg(DIM)),
        Span::styled(
            rtl_display(v),
            if highlight {
                Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            },
        ),
    ])
}

fn ui(f: &mut Frame, app: &App) {
    match app.screen {
        Screen::Welcome => {
            let area = scaffold(f, "WordPress installer for cPanel / DirectAdmin",
                "ready", "Enter begin · q quit");
            let text = vec![
                Line::from("Installs WordPress (fa_IR) on a hosting account:"),
                Line::from(""),
                Line::from(Span::styled("  1  create MySQL database + user (cPanel UAPI / DirectAdmin)", Style::default())),
                Line::from(Span::styled("  2  download and install WordPress with wp-cli (--allow-root)", Style::default())),
                Line::from(Span::styled("  3  fix file ownership for the account", Style::default())),
                Line::from(""),
                Line::from(Span::styled("Press Enter to begin.", Style::default().fg(OK_COLOR))),
            ];
            f.render_widget(Paragraph::new(text), area);
        }

        Screen::MainMenu => {
            let area = scaffold(f, "select task",
                "menu", "↑↓ choose · Enter next · Esc back");
            let entry = |idx: usize, name: &str, detail: &str| -> Line<'static> {
                let selected = app.menu_choice == idx;
                let style = if selected {
                    Style::default().bg(SEL_BG).add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                Line::from(vec![
                    Span::styled(format!("{:<28}", name), style),
                    Span::styled(detail.to_string(), style.fg(DIM)),
                ])
            };
            let lines = vec![
                entry(0, "Install WordPress", "fa_IR, database + wp-cli"),
                Line::from(""),
                entry(1, "Transfer email from backup", "cPanel/DirectAdmin backup → this server"),
            ];
            f.render_widget(Paragraph::new(lines), area);
        }

        Screen::MailDetails => {
            let area = scaffold(f, "step 2/3 — mail transfer details",
                &format!("{} · mail · 2/3", app.panel.name()),
                "Tab/↑↓ field · Enter next · Esc back");
            draw_field_rows(f, area, &app.mail_fields, Some(app.focused), &app.mail_error);
        }

        Screen::MailConfirm => {
            let plan = app.mail_plan.as_ref().unwrap();
            let area = scaffold(f, "step 3/3 — confirm mail transfer",
                &format!("{} · mail · 3/3", app.panel.name()),
                "Enter transfer · Esc back");
            let w = 20;
            let lines = vec![
                kv_line("destination panel", plan.panel_dest.name(), w, false),
                kv_line("account", &plan.user, w, false),
                kv_line("domain", &plan.domain, w, false),
                kv_line("backup file", &plan.backup_path, w, false),
                kv_line("user home", &plan.user_home, w, false),
                kv_line("restore passwords", if plan.restore_passwords { "yes" } else { "no" }, w, false),
                Line::from(""),
                Line::from(Span::styled(
                    "Existing mail data for matching accounts will be REPLACED.",
                    Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
                )),
            ];
            f.render_widget(Paragraph::new(lines), area);
        }

        Screen::MailSuccess => {
            let r = app.mail_result.as_ref().unwrap();
            let area = scaffold(f, "mail transfer complete",
                &format!("{} · done", app.panel.name()),
                "q quit");
            let mut lines = vec![
                Line::from(format!("{} account(s) created and transferred, {} failed.",
                    r.created.len(), r.failed.len())),
                Line::from(""),
            ];
            for (email, pass) in r.created.iter().take(12) {
                lines.push(Line::from(vec![
                    Span::styled(format!("  {email:<36}"), Style::default()),
                    Span::styled(pass.clone(), Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD)),
                ]));
            }
            if r.created.len() > 12 {
                lines.push(Line::from(Span::styled(
                    format!("  … and {} more (see password file)", r.created.len() - 12),
                    Style::default().fg(DIM),
                )));
            }
            for fail in r.failed.iter().take(6) {
                lines.push(Line::from(Span::styled(
                    format!("  ✘ {fail}"),
                    Style::default().fg(ERR_COLOR),
                )));
            }
            lines.push(Line::from(""));
            if r.restored_passwords {
                lines.push(Line::from(Span::styled(
                    "Original password hashes were restored from the backup.",
                    Style::default().fg(OK_COLOR),
                )));
            }
            lines.push(Line::from(Span::styled(
                format!("Passwords saved to {} (chmod 600)", r.password_file),
                Style::default().fg(OK_COLOR),
            )));
            lines.push(Line::from(Span::styled(
                format!("Log: {MAIL_LOG}"),
                Style::default().fg(DIM),
            )));
            f.render_widget(Paragraph::new(lines), area);
        }

        Screen::PanelSelect => {
            let area = scaffold(f, "select control panel",
                "panel", "↑↓ choose · Enter next · Esc back");
            let entry = |idx: usize, name: &str, detail: &str, detected: bool| -> Line<'static> {
                let selected = app.panel_choice == idx;
                let style = if selected {
                    Style::default().bg(SEL_BG).add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                Line::from(vec![
                    Span::styled(format!("{:<14}", name), style),
                    Span::styled(format!("{:<38}", detail), style.fg(DIM)),
                    Span::styled(
                        if detected { "[detected]" } else { "" }.to_string(),
                        style.fg(OK_COLOR),
                    ),
                ])
            };
            let mut lines = vec![
                entry(0, "cPanel", "database via UAPI", detect_cpanel()),
                Line::from(""),
                entry(1, "DirectAdmin", "database via da_admin MySQL", detect_directadmin()),
            ];
            if let Some(err) = &app.panel_error {
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    err.clone(),
                    Style::default().fg(ERR_COLOR).add_modifier(Modifier::BOLD),
                )));
            }
            f.render_widget(Paragraph::new(lines), area);
        }

        Screen::Username => {
            let area = scaffold(f, &format!("step 1/4 — {} account", app.panel.name()),
                &format!("{} · 1/4", app.panel.name()),
                "Enter next · Esc back");
            draw_field_rows(f, area, std::slice::from_ref(&app.username_field), Some(0), &app.username_error);
        }

        Screen::DomainSelect => {
            let area = scaffold(f, "select domain / subdomain",
                &format!("{} · {} domain(s)", app.panel.name(), app.domains.len()),
                "↑↓ choose · Enter next · Esc back");
            let visible = area.height.saturating_sub(1) as usize;
            let skip = app.domain_choice.saturating_sub(visible.saturating_sub(1));
            let dom_w = app.domains.iter().map(|(d, _, _)| d.chars().count()).max().unwrap_or(10) + 3;
            let lines: Vec<Line> = app.domains.iter().enumerate()
                .skip(skip).take(visible)
                .map(|(i, (domain, docroot, kind))| {
                    let selected = i == app.domain_choice;
                    let style = if selected {
                        Style::default().bg(SEL_BG).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    };
                    Line::from(vec![
                        Span::styled(format!("{:<7}", kind), style.fg(if kind == "main" { ACCENT } else { DIM })),
                        Span::styled(format!("{domain:<dom_w$}"), style),
                        Span::styled(docroot.clone(), style.fg(DIM)),
                    ])
                })
                .collect();
            f.render_widget(Paragraph::new(lines), area);
        }

        Screen::SiteDetails => {
            let area = scaffold(f, "step 2/4 — site details",
                &format!("{} · 2/4", app.panel.name()),
                "Tab/↑↓ field · Enter next · Esc back");
            draw_field_rows(f, area, &app.site_fields, Some(app.focused), &app.site_error);
        }

        Screen::AdminDetails => {
            let area = scaffold(f, "step 3/4 — admin account",
                &format!("{} · 3/4", app.panel.name()),
                "Tab/↑↓ field · Enter next · Esc back");
            draw_field_rows(f, area, &app.admin_fields, Some(app.focused), &app.admin_error);
        }

        Screen::Confirm => {
            let plan = app.plan.as_ref().unwrap();
            let area = scaffold(f, "step 4/4 — confirm",
                &format!("{} · 4/4", app.panel.name()),
                "Enter install · Esc back");
            let w = 16;
            let lines = vec![
                kv_line("panel", plan.panel.name(), w, false),
                kv_line("account", &plan.cpuser, w, false),
                kv_line("site url", &plan.site_url, w, false),
                kv_line("docroot", &plan.docroot, w, false),
                kv_line("title", &plan.title, w, false),
                kv_line("admin user", &plan.admin_user, w, false),
                kv_line("admin email", &plan.admin_email, w, false),
                kv_line("database", &plan.db_name, w, false),
                kv_line("db user", &plan.db_user, w, false),
                Line::from(""),
                Line::from(Span::styled(
                    "Enter will modify the server.",
                    Style::default().fg(Color::Yellow).add_modifier(Modifier::BOLD),
                )),
            ];
            f.render_widget(Paragraph::new(lines), area);
        }

        Screen::Installing => {
            // elapsed time for the current step, with a gentle creep on the
            // bar so long steps (the WordPress download) visibly progress
            let elapsed = app.step_started.map(|t| t.elapsed().as_secs()).unwrap_or(0);
            let creep = ((elapsed / 2) as u16).min(24);
            let pct = (app.progress_pct + creep).min(99).max(app.progress_pct);
            let label = if elapsed >= 1 {
                format!("{}  ({elapsed}s)", app.progress_label)
            } else {
                app.progress_label.clone()
            };

            let title = if app.task == Task::MailTransfer { "transferring email" } else { "installing" };
            let area = scaffold(f, title,
                &format!("{} · {title} {pct}%", app.panel.name()),
                "please wait");
            let rows = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(1), Constraint::Length(1), Constraint::Length(1), Constraint::Min(1)])
                .split(area);
            f.render_widget(
                Paragraph::new(Line::from(Span::raw(label))),
                rows[0],
            );
            let gauge = Gauge::default()
                .gauge_style(Style::default().fg(ACCENT).bg(Color::Indexed(236)))
                .percent(pct)
                .label(format!("{pct}%"));
            f.render_widget(gauge, rows[1]);
            let items: Vec<ListItem> = app
                .done_steps
                .iter()
                .map(|s| {
                    ListItem::new(Line::from(vec![
                        Span::styled("✔ ", Style::default().fg(OK_COLOR)),
                        Span::styled(s.clone(), Style::default().fg(DIM)),
                    ]))
                })
                .collect();
            f.render_widget(List::new(items), rows[3]);
        }

        Screen::Success => {
            let plan = app.plan.as_ref().unwrap();
            let area = scaffold(f, "installation complete",
                &format!("{} · done", app.panel.name()),
                "s save credentials · q quit");
            let w = 16;
            let mut lines = vec![
                kv_line("site url", &plan.site_url, w, false),
                kv_line("admin url", &format!("{}/wp-admin", plan.site_url.trim_end_matches('/')), w, false),
                kv_line("admin user", &plan.admin_user, w, false),
                kv_line("admin password", &plan.admin_pass, w, true),
                kv_line("admin email", &plan.admin_email, w, false),
                Line::from(""),
                kv_line("database", &plan.db_name, w, false),
                kv_line("db user", &plan.db_user, w, false),
                kv_line("db password", &plan.db_pass, w, true),
                kv_line("db host", "localhost", w, false),
                Line::from(""),
            ];
            match &app.credentials_saved {
                Some(path) => lines.push(Line::from(Span::styled(
                    format!("credentials saved to {path} (chmod 600)"),
                    Style::default().fg(OK_COLOR),
                ))),
                None => lines.push(Line::from(Span::styled(
                    "credentials are not stored anywhere — press s to save to /root (600)",
                    Style::default().fg(Color::Yellow),
                ))),
            }
            f.render_widget(Paragraph::new(lines), area);
        }

        Screen::Failed => {
            let area = scaffold(f, "installation failed",
                "failed · rolled back", "q quit");
            let mut lines = vec![
                Line::from(Span::styled(
                    app.fail_message.clone(),
                    Style::default().fg(ERR_COLOR).add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from("All changes were rolled back (database, db user, files)."),
                Line::from(""),
                Line::from(Span::styled("last log lines:", Style::default().fg(DIM))),
            ];
            for l in app.fail_log.lines() {
                lines.push(Line::from(Span::styled(
                    l.to_string(),
                    Style::default().fg(DIM),
                )));
            }
            f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
        }
    }
}

// ---------------------------------------------------------------------------
// Event handling
// ---------------------------------------------------------------------------

fn handle_key(app: &mut App, code: KeyCode, mods: KeyModifiers) {
    // global quit
    if code == KeyCode::Char('c') && mods.contains(KeyModifiers::CONTROL) {
        if app.screen != Screen::Installing {
            app.should_quit = true;
        }
        return;
    }

    match app.screen {
        Screen::Welcome => match code {
            KeyCode::Enter => app.screen = Screen::MainMenu,
            KeyCode::Char('q') | KeyCode::Esc => app.should_quit = true,
            _ => {}
        },

        Screen::MainMenu => match code {
            KeyCode::Up | KeyCode::Down | KeyCode::Tab => app.menu_choice = 1 - app.menu_choice,
            KeyCode::Enter => {
                app.task = if app.menu_choice == 0 { Task::InstallWp } else { Task::MailTransfer };
                app.screen = Screen::PanelSelect;
            }
            KeyCode::Esc => app.screen = Screen::Welcome,
            KeyCode::Char('q') => app.should_quit = true,
            _ => {}
        },

        Screen::PanelSelect => match code {
            KeyCode::Up | KeyCode::Down | KeyCode::Tab => {
                app.panel_choice = 1 - app.panel_choice;
                app.panel_error = None;
            }
            KeyCode::Enter => {
                let (panel, present) = if app.panel_choice == 0 {
                    (Panel::Cpanel, detect_cpanel())
                } else {
                    (Panel::DirectAdmin, detect_directadmin())
                };
                if !present {
                    app.panel_error =
                        Some(format!("{} does not appear to be installed on this server.", panel.name()));
                } else {
                    app.panel = panel;
                    app.panel_error = None;
                    app.username_field.label = format!("{} username", panel.name());
                    app.screen = Screen::Username;
                }
            }
            KeyCode::Esc => app.screen = Screen::MainMenu,
            _ => {}
        },

        Screen::Username => match code {
            KeyCode::Enter => {
                if validate_username(app) {
                    match app.task {
                        Task::InstallWp => {
                            let user = app.username_field.value.trim().to_string();
                            app.domains = list_domains(app.panel, &user);
                            app.domain_choice = 0;
                            app.screen = Screen::DomainSelect;
                        }
                        Task::MailTransfer => {
                            app.build_mail_fields();
                            app.screen = Screen::MailDetails;
                        }
                    }
                }
            }
            KeyCode::Esc => app.screen = Screen::PanelSelect,
            KeyCode::Backspace => { app.username_field.value.pop(); }
            KeyCode::Char(c) => app.username_field.value.push(c),
            _ => {}
        },

        Screen::DomainSelect => match code {
            KeyCode::Down | KeyCode::Tab => {
                app.domain_choice = (app.domain_choice + 1) % app.domains.len().max(1);
            }
            KeyCode::Up | KeyCode::BackTab => {
                let n = app.domains.len().max(1);
                app.domain_choice = (app.domain_choice + n - 1) % n;
            }
            KeyCode::Enter => {
                app.build_site_fields();
                app.focused = 0;
                app.screen = Screen::SiteDetails;
            }
            KeyCode::Esc => app.screen = Screen::Username,
            _ => {}
        },

        Screen::SiteDetails | Screen::AdminDetails | Screen::MailDetails => {
            let (fields, next, back): (&mut Vec<TextField>, Screen, Screen) = match app.screen {
                Screen::SiteDetails => (&mut app.site_fields, Screen::AdminDetails, Screen::Username),
                Screen::AdminDetails => (&mut app.admin_fields, Screen::Confirm, Screen::SiteDetails),
                _ => (&mut app.mail_fields, Screen::MailConfirm, Screen::Username),
            };
            let n = fields.len();
            match code {
                KeyCode::Tab | KeyCode::Down => app.focused = (app.focused + 1) % n,
                KeyCode::BackTab | KeyCode::Up => app.focused = (app.focused + n - 1) % n,
                KeyCode::Backspace => { fields[app.focused].value.pop(); }
                KeyCode::Char(c) => fields[app.focused].value.push(c),
                KeyCode::Esc => {
                    app.focused = 0;
                    app.screen = back;
                }
                KeyCode::Enter => {
                    let ok = match app.screen {
                        Screen::SiteDetails => validate_site(app),
                        Screen::AdminDetails => validate_admin(app),
                        _ => validate_mail(app),
                    };
                    if ok {
                        match next {
                            Screen::AdminDetails => app.build_admin_fields(),
                            Screen::Confirm => app.build_plan(),
                            _ => app.build_mail_plan(),
                        }
                        app.focused = 0;
                        app.screen = next;
                    }
                }
                _ => {}
            }
        }

        Screen::MailConfirm => match code {
            KeyCode::Enter => {
                let (tx, rx) = mpsc::channel();
                spawn_mail_transfer(app.mail_plan.as_ref().unwrap(), tx);
                app.rx = Some(rx);
                app.progress_pct = 0;
                app.progress_label = "Starting…".into();
                app.done_steps.clear();
                app.screen = Screen::Installing;
            }
            KeyCode::Esc => app.screen = Screen::MailDetails,
            _ => {}
        },

        Screen::MailSuccess => match code {
            KeyCode::Char('q') | KeyCode::Esc => app.should_quit = true,
            _ => {}
        },

        Screen::Confirm => match code {
            KeyCode::Enter => {
                let (tx, rx) = mpsc::channel();
                spawn_installer(app.plan.as_ref().unwrap(), tx);
                app.rx = Some(rx);
                app.progress_pct = 0;
                app.progress_label = "Starting…".into();
                app.screen = Screen::Installing;
            }
            KeyCode::Esc => app.screen = Screen::AdminDetails,
            _ => {}
        },

        Screen::Installing => {} // no input while installing

        Screen::Success => match code {
            KeyCode::Char('q') | KeyCode::Esc => app.should_quit = true,
            KeyCode::Char('s') => {
                if app.credentials_saved.is_none() {
                    let plan = app.plan.as_ref().unwrap();
                    let path = format!("/root/wp-credentials-{}.txt", plan.cpuser);
                    let body = format!(
                        "Site URL       : {}\nAdmin URL      : {}/wp-admin\nAdmin user     : {}\nAdmin password : {}\nAdmin email    : {}\nDatabase       : {}\nDB user        : {}\nDB password    : {}\nDB host        : localhost\n",
                        plan.site_url,
                        plan.site_url.trim_end_matches('/'),
                        plan.admin_user, plan.admin_pass, plan.admin_email,
                        plan.db_name, plan.db_user, plan.db_pass,
                    );
                    if fs::write(&path, body).is_ok() {
                        let _ = run("chmod", &["600", &path]);
                        app.credentials_saved = Some(path);
                    }
                }
            }
            _ => {}
        },

        Screen::Failed => match code {
            KeyCode::Char('q') | KeyCode::Esc => app.should_quit = true,
            _ => {}
        },
    }
}

// ---------------------------------------------------------------------------
// main
// ---------------------------------------------------------------------------

fn preflight() -> Result<(), String> {
    // root check (uid 0)
    let uid = libc_geteuid();
    if uid != 0 {
        return Err("This program must be run as root.".into());
    }
    if !detect_cpanel() && !detect_directadmin() {
        return Err("Neither cPanel nor DirectAdmin was detected on this server.".into());
    }
    // wp-cli is only required for the WordPress task; checked there.
    Ok(())
}

// minimal FFI to avoid pulling the libc crate
extern "C" {
    fn geteuid() -> u32;
}
fn libc_geteuid() -> u32 {
    unsafe { geteuid() }
}

fn main() -> io::Result<()> {
    if let Err(e) = preflight() {
        eprintln!("{e}");
        std::process::exit(1);
    }

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new();
    let res = run_app(&mut terminal, &mut app);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;

    if let Err(e) = res {
        eprintln!("error: {e}");
    }
    io::stdout().flush()?;
    Ok(())
}

fn run_app(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> io::Result<()> {
    loop {
        // drain progress messages from the worker
        if let Some(rx) = &app.rx {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    Progress::Step(pct, label) => {
                        app.progress_pct = pct;
                        app.progress_label = label;
                        app.step_started = Some(Instant::now());
                    }
                    Progress::StepDone(label) => app.done_steps.push(label),
                    Progress::Finished => {
                        app.rx = None;
                        app.screen = Screen::Success;
                        break;
                    }
                    Progress::MailDone(result) => {
                        app.rx = None;
                        app.mail_result = Some(result);
                        app.screen = Screen::MailSuccess;
                        break;
                    }
                    Progress::Error(msg, log) => {
                        app.rx = None;
                        app.fail_message = msg;
                        app.fail_log = log;
                        app.screen = Screen::Failed;
                        break;
                    }
                }
            }
        }

        terminal.draw(|f| ui(f, app))?;

        // poll so the gauge keeps updating while the worker runs
        if event::poll(Duration::from_millis(100))? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    handle_key(app, key.code, key.modifiers);
                }
            }
        }

        if app.should_quit {
            return Ok(());
        }
    }
}
