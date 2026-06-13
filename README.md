# wp-installer-tui

A Ratatui-based TUI WordPress installer for cPanel and DirectAdmin servers.

## What it does

Wizard flow: Welcome → cPanel username → Site details → Admin account → Confirm
→ Install (live progress gauge + step log) → Success (credentials) / Failed (rollback).

Install steps run in a background thread:
1. Create MySQL database via cPanel UAPI (tracked by cPanel, included in backups)
2. Create database user + grant ALL privileges
3. `wp core download --locale=fa_IR --allow-root`
4. `wp config create --allow-root`
5. `wp core install --skip-email --allow-root`
6. `chown -R user:user` docroot, 755/644 perms, 600 on wp-config.php

On any failure: automatic rollback of the DB, DB user, and downloaded files.
On success: press `s` to save credentials to `/root/wp-credentials-<user>.txt` (chmod 600).

## Requirements (runtime)

- A cPanel server (uses `uapi` and `/var/cpanel/users/<user>`)
- `wp` (wp-cli) in PATH
- Run as root

## Build

    cargo build --release
    # binary: target/release/wp-installer-tui  (~800 KB, no runtime deps)

Tip: build with a musl target for a fully static binary you can copy to any server:

    rustup target add x86_64-unknown-linux-musl
    cargo build --release --target x86_64-unknown-linux-musl

## Keys

- Tab / ↑↓ — switch field
- Enter — next step / confirm
- Esc — back
- s — save credentials (success screen)
- q / Ctrl+C — quit

## DirectAdmin support

The wizard auto-detects which panel is installed (selection screen shows a
[detected] marker; if both are present you choose).

- Account validation: /usr/local/directadmin/data/users/<user>/user.conf
- Domain default: `domain=` from user.conf, docroot /home/<user>/domains/<domain>/public_html
- Database: created directly in MySQL using the da_admin credentials from
  /usr/local/directadmin/conf/mysql.conf — DirectAdmin lists databases by the
  `user_` prefix convention, so they appear in the panel automatically.
  The password is passed via a temporary 600-perm defaults file, never on the
  command line.
- Rollback: DROP USER / DROP DATABASE on failure.

## v1.1 changes

- RTL/Persian display: Arabic-script text (e.g. the site title سایت من) is
  reshaped into contextual presentation forms and bidi-reordered for terminal
  display. The logical Unicode string is preserved and passed to wp-cli
  unchanged, so WordPress always receives correct text.
- The username prompt now follows the selected panel (DirectAdmin username /
  cPanel username).
- The progress bar shows elapsed time per step and creeps during the
  WordPress download; the step log records the download duration.
- UI redesigned in the style of csvlens: full-screen layout, no boxes,
  bottom status bar with context (left) and key hints (right), row-highlight
  field selection.

## v1.2 — Email transfer from backup

New main menu: Install WordPress / Transfer email from backup.
Mail transfer (port of mail-transfer.py): extracts .tar/.tar.gz/.tgz/.gz/.zst/.tar.zst
backups natively (tar+flate2+zstd crates) with progress; auto-detects SOURCE panel
from backup layout (homedir/=cPanel, imap/=DirectAdmin) and supports cross-panel
restores; detects user home in /home or /home2 (editable); finds accounts for the
domain; creates mailboxes (cPanel: uapi Email::add_pop quota=10000; DirectAdmin:
`da api-url` rewritten to server-IP:2222 → CMD_EMAIL_POP, checks HTTP 200 and
error flag); wipes existing maildir and copies backup mail (cp -a); chowns
user:user (cPanel) or user:mail (DA); optional restore of original password
hashes (homedir/etc/<domain>/shadow or backup/<domain>/email/passwd → dest
shadow or /etc/virtual/<domain>/passwd); per-account 12-char passwords saved to
/root/email-passwords-<user>-<domain>.txt (600); logs to
/var/log/email_transfer.log; cleans extraction dir. Per-account failures are
logged and skipped, not fatal. wp-cli/MySQL checks now apply only to the
WordPress task.
