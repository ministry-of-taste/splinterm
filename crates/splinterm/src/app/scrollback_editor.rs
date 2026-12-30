//! Open-scrollback-in-`$EDITOR` capture and local floating scratchpad service.
//!
//! Security & resource invariants:
//! - Bounded fetch: capped at [`MAX_CAPTURE_LINES`] (10,000 lines) and
//!   [`MAX_CAPTURE_BYTES`] (8 MiB).
//! - Untrusted terminal text is sanitized: ANSI escape sequences (CSI, OSC,
//!   DCS/APC/PM/SOS, 2-byte ESC), C0/C1 controls, and `BiDi` overrides are
//!   stripped, retaining only printable text plus `\n` and `\t`.
//! - Temp file is created exclusively (`O_CREAT | O_EXCL | O_NOFOLLOW`,
//!   mode `0o600`) inside `$XDG_RUNTIME_DIR/splinterm/capture/` (0o700,
//!   no-symlink verified).
//! - `$VISUAL` / `$EDITOR` / `[scrollback] editor` is parsed into direct argv
//!   (never executed through `sh -c`) and validated against empty/NUL/shell
//!   metacharacters.
//! - Launched in a **local floating scratchpad pane** (connecting
//!   `EndpointId::Local` on demand even when capturing a remote tab), and the
//!   temp file is deleted when that pane exits (or immediately on launch failure).

use std::{
    env,
    ffi::OsString,
    fs::{self, OpenOptions},
    io::Write as _,
    os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use splinterm::{automation::Connection, config::AppConfig, endpoint::ConnectionFactory};
use splinterm_core::{DojoId, FloatingRect, SplintId, TopologyRevision};
use splinterm_protocol::{MAX_SCROLLBACK_PAGE_ROWS, Request, Response, TerminalRow};
use uuid::Uuid;

use super::session_catalog::launch_parameters;

/// Maximum retained scrollback + visible rows exported to `$EDITOR`.
pub(in crate::app) const MAX_CAPTURE_LINES: usize = 10_000;
/// Maximum UTF-8 byte size written to the scrollback capture file (8 MiB).
pub(in crate::app) const MAX_CAPTURE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum consecutive `ScrollbackResyncRequired` retries before stopping pagination.
pub(in crate::app) const MAX_SCROLLBACK_RESYNC_RETRIES: usize = 8;
/// Fallback editor when neither `[scrollback] editor`, `$VISUAL`, nor `$EDITOR` is set.
const DEFAULT_FALLBACK_EDITOR: &str = "vi";

/// Advances the scrollback pagination revision on `ScrollbackResyncRequired` up
/// to [`MAX_SCROLLBACK_RESYNC_RETRIES`] consecutive retries, preventing infinite
/// loops against rapidly mutating panes or misbehaving remotes.
#[must_use]
pub(in crate::app) fn next_scrollback_resync_revision(
    current_revision: u64,
    history_generation: u64,
    response_revision: u64,
    response_generation: u64,
    retries: &mut usize,
) -> Option<u64> {
    if response_generation == history_generation
        && response_revision > current_revision
        && *retries < MAX_SCROLLBACK_RESYNC_RETRIES
    {
        *retries += 1;
        Some(response_revision)
    } else {
        None
    }
}

/// RAII handle owning one `0o600` scrollback capture file; removes it on drop.
#[derive(Debug)]
pub(in crate::app) struct CaptureFileGuard {
    path: PathBuf,
}

impl CaptureFileGuard {
    #[must_use]
    pub(in crate::app) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CaptureFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Strips ANSI escape sequences, C0/C1 controls, and `BiDi` formatting characters
/// from terminal output while preserving `\n` and `\t`.
#[must_use]
pub(in crate::app) fn sanitize_scrollback_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_CAPTURE_BYTES));
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                // CSI: ESC [ ... final byte 0x40..=0x7E
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                // OSC / DCS / SOS / PM / APC: ESC ] / P / X / ^ / _ ... BEL or ST (ESC \)
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                // 2-byte escape or intermediate + final
                Some(next) if (' '..='/').contains(&next) => {
                    chars.next();
                    for follow in chars.by_ref() {
                        if ('0'..='~').contains(&follow) {
                            break;
                        }
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        // Keep newline and tab; drop all other C0, DEL, C1, and BiDi overrides.
        if ch == '\n' || ch == '\t' {
            out.push(ch);
            continue;
        }
        if ch.is_control()
            || matches!(
                ch,
                '\u{061c}'
                    | '\u{200e}'..='\u{200f}'
                    | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}'
            )
        {
            continue;
        }
        out.push(ch);
    }
    out
}

/// Resolves and validates the direct-argv editor command.
/// Priority: `[scrollback] editor` > `$VISUAL` > `$EDITOR` > `vi`.
/// Never wraps in `sh -c`.
pub(in crate::app) fn resolve_editor_argv(
    configured: Option<&[String]>,
    visual: Option<&OsString>,
    editor: Option<&OsString>,
) -> Result<Vec<String>> {
    if let Some(argv) = configured {
        validate_editor_argv(argv)?;
        return Ok(argv.to_vec());
    }
    for (name, candidate) in [("VISUAL", visual), ("EDITOR", editor)] {
        let Some(raw) = candidate else {
            continue;
        };
        let text = raw
            .to_str()
            .with_context(|| format!("${name} is not valid UTF-8"))?
            .trim();
        if text.is_empty() {
            continue;
        }
        let argv = split_direct_editor_command(text)
            .with_context(|| format!("invalid ${name} command"))?;
        validate_editor_argv(&argv).with_context(|| format!("invalid ${name}"))?;
        return Ok(argv);
    }
    Ok(vec![DEFAULT_FALLBACK_EDITOR.to_owned()])
}

fn validate_editor_argv(argv: &[String]) -> Result<()> {
    ensure!(!argv.is_empty(), "scrollback editor argv must not be empty");
    ensure!(
        !argv[0].trim().is_empty(),
        "scrollback editor executable must not be empty"
    );
    for arg in argv {
        ensure!(
            !arg.contains('\0') && !arg.chars().any(char::is_control),
            "scrollback editor argv contains forbidden control or NUL characters"
        );
    }
    // Explicitly forbid invoking a shell wrapper via `-c`.
    let program = Path::new(&argv[0])
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&argv[0]);
    if matches!(program, "sh" | "bash" | "zsh" | "fish" | "dash" | "ksh")
        && argv.iter().any(|arg| arg == "-c" || arg == "-lc")
    {
        bail!("scrollback editor must be a direct executable argv, never a shell -c command");
    }
    Ok(())
}

/// Minimal whitespace/quote splitter that rejects shell metacharacters (`|`, `&`,
/// `;`, `<`, `>`, `` ` ``, `$`, `(`, `)`) so `$VISUAL`/`$EDITOR` can never
/// smuggle shell syntax.
fn split_direct_editor_command(input: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\0' || ch.is_control() {
            bail!("editor command contains a control or NUL character");
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '\\' {
                let Some(escaped) = chars.next() else {
                    bail!("unterminated escape in editor command");
                };
                current.push(escaped);
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '|' | '&' | ';' | '<' | '>' | '`' | '$' | '(' | ')' => {
                bail!("shell metacharacter '{ch}' is forbidden in direct-argv editor command");
            }
            c if c.is_whitespace() => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            other => current.push(other),
        }
    }
    if in_single || in_double {
        bail!("unterminated quote in editor command");
    }
    if !current.is_empty() {
        args.push(current);
    }
    ensure!(!args.is_empty(), "editor command is empty");
    Ok(args)
}

/// Ensures `$XDG_RUNTIME_DIR/splinterm/capture/` exists with mode `0o700` and
/// no symlink components at the final directories.
fn ensure_capture_dir(runtime_dir: &Path) -> Result<PathBuf> {
    ensure!(
        runtime_dir.is_absolute(),
        "XDG_RUNTIME_DIR must be an absolute path"
    );
    let base = runtime_dir.join("splinterm");
    create_private_dir(&base)?;
    let capture = base.join("capture");
    create_private_dir(&capture)?;
    Ok(capture)
}

fn create_private_dir(path: &Path) -> Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            ensure!(
                meta.file_type().is_dir() && !meta.file_type().is_symlink(),
                "capture path {} must be a real directory, not a symlink",
                path.display()
            );
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = fs::DirBuilder::new();
            builder.mode(0o700);
            match builder.create(path) {
                Ok(()) => Ok(()),
                Err(create_err) if create_err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let meta = fs::symlink_metadata(path)?;
                    ensure!(
                        meta.file_type().is_dir() && !meta.file_type().is_symlink(),
                        "capture path {} must be a real directory, not a symlink",
                        path.display()
                    );
                    Ok(())
                }
                Err(create_err) => Err(create_err)
                    .with_context(|| format!("create capture directory {}", path.display())),
            }
        }
        Err(error) => {
            Err(error).with_context(|| format!("inspect capture directory {}", path.display()))
        }
    }
}

/// Creates a `0o600` `O_CREAT | O_EXCL | O_NOFOLLOW` temp file inside
/// `<runtime_dir>/splinterm/capture/` and writes the sanitized bounded capture.
pub(in crate::app) fn write_capture_file_in(
    runtime_dir: &Path,
    sanitized_content: &str,
) -> Result<CaptureFileGuard> {
    let dir = ensure_capture_dir(runtime_dir)?;
    let path = dir.join(format!("capture-{}.txt", Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .with_context(|| format!("create exclusive capture file {}", path.display()))?;
    let bytes = truncate_utf8_bytes(sanitized_content, MAX_CAPTURE_BYTES);
    if let Err(error) = file
        .write_all(bytes.as_bytes())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = fs::remove_file(&path);
        return Err(error).with_context(|| format!("write capture file {}", path.display()));
    }
    Ok(CaptureFileGuard { path })
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Collects bounded, sanitized plain text from retained scrollback + visible
/// screen rows of `splint_id` on `connection` (capped at [`MAX_CAPTURE_LINES`]
/// and [`MAX_CAPTURE_BYTES`]).
#[allow(
    clippy::too_many_lines,
    reason = "bounded scrollback pagination, retry cap, and sanitization share one capture flow"
)]
pub(in crate::app) async fn fetch_bounded_scrollback_text(
    connection: &mut Connection,
    dojo_id: DojoId,
    splint_id: SplintId,
    incarnation: u64,
) -> Result<String> {
    ensure!(
        matches!(connection.request(Request::RequestAccess {
        splint_id, incarnation,
        scopes: vec![splinterm_protocol::AccessScope::Observe, splinterm_protocol::AccessScope::Scrollback],
    }).await?, Response::AccessGranted { dojo_id: granted, .. } if granted == dojo_id),
        "scrollback source was closed or moved"
    );
    connection.disable_terminal_images();
    let Response::Attached {
        subscription_id,
        snapshot,
        provenance,
    } = connection
        .request(Request::Attach {
            splint_id,
            incarnation: Some(incarnation),
            scrollback_rows: splinterm_protocol::MAX_SNAPSHOT_SCROLLBACK_ROWS,
            omit_images: false,
        })
        .await?
    else {
        bail!("splinterd did not return snapshot for scrollback capture");
    };
    let _ = connection
        .request(Request::Detach { subscription_id })
        .await;
    ensure!(
        provenance.dojo_id == dojo_id
            && provenance.splint_id == splint_id
            && provenance.incarnation == incarnation
            && snapshot.splint_id == splint_id
            && snapshot.incarnation == incarnation,
        "scrollback source changed before capture"
    );
    snapshot
        .validate()
        .map_err(|error| anyhow::anyhow!(error.message))?;

    let mut ordered_pages: Vec<Vec<TerminalRow>> = Vec::new();
    let mut collected_rows = snapshot.scrollback_rows.len() + snapshot.visible_rows.len();
    let mut before_row_id = snapshot
        .scrollback_rows
        .first()
        .or_else(|| snapshot.visible_rows.first())
        .and_then(|row| row.row_id);
    let mut terminal_revision = snapshot.revision;
    let history_generation = snapshot.history_generation;
    let mut resync_retries = 0usize;

    while collected_rows < MAX_CAPTURE_LINES {
        let Some(before) = before_row_id else {
            break;
        };
        if before <= 1 {
            break;
        }
        let max_rows = MAX_SCROLLBACK_PAGE_ROWS.min(MAX_CAPTURE_LINES - collected_rows);
        let response = connection
            .request(Request::ScrollbackPage {
                splint_id,
                incarnation,
                terminal_revision,
                history_generation,
                before_row_id: before,
                max_rows,
            })
            .await?;
        match response {
            Response::ScrollbackPage { page, provenance } => {
                ensure!(
                    provenance.dojo_id == dojo_id
                        && provenance.splint_id == splint_id
                        && provenance.incarnation == incarnation
                        && page.splint_id == splint_id
                        && page.incarnation == incarnation
                        && page.history_generation == history_generation,
                    "scrollback source changed during capture"
                );
                resync_retries = 0;
                if page.rows.is_empty() {
                    break;
                }
                let next_before = page.rows.first().and_then(|row| row.row_id);
                let has_older = page.has_older;
                collected_rows += page.rows.len();
                ordered_pages.push(page.rows);
                if !has_older {
                    break;
                }
                before_row_id = next_before;
            }
            Response::ScrollbackResyncRequired {
                current_revision,
                history_generation: current_gen,
                ..
            } => {
                let Some(next_revision) = next_scrollback_resync_revision(
                    terminal_revision,
                    history_generation,
                    current_revision,
                    current_gen,
                    &mut resync_retries,
                ) else {
                    break;
                };
                terminal_revision = next_revision;
            }
            _ => bail!("splinterd returned unexpected response during scrollback capture"),
        }
    }

    let mut lines: Vec<String> = Vec::with_capacity(collected_rows.min(MAX_CAPTURE_LINES));
    for page in ordered_pages.into_iter().rev() {
        for row in page {
            lines.push(row_plain_text(&row));
        }
    }
    for row in snapshot.scrollback_rows {
        lines.push(row_plain_text(&row));
    }
    for row in snapshot.visible_rows {
        lines.push(row_plain_text(&row));
    }
    // Keep only the newest MAX_CAPTURE_LINES lines if snapshot + pages slightly overshot.
    if lines.len() > MAX_CAPTURE_LINES {
        let drop_count = lines.len() - MAX_CAPTURE_LINES;
        lines.drain(..drop_count);
    }
    let joined = lines.join("\n");
    let sanitized = sanitize_scrollback_text(&joined);
    Ok(truncate_utf8_bytes(&sanitized, MAX_CAPTURE_BYTES).to_owned())
}

pub(in crate::app) fn row_plain_text(row: &TerminalRow) -> String {
    let mut text = wrapped_row_text(row);
    text.truncate(text.trim_end().len());
    text
}

/// A soft wrap retains explicit spaces and skips unoccupied end padding.
pub(in crate::app) fn wrapped_row_text(row: &TerminalRow) -> String {
    let mut text = String::new();
    let mut used = 0;
    for cell in &row.cells {
        if cell.spacer_remaining.is_some() {
            continue;
        }
        if cell.content.is_empty() {
            text.push(' ');
        } else {
            text.push_str(&cell.content);
            used = text.len();
        }
    }
    text.truncate(used);
    text
}

/// Publish an already sanitized capture only after the destination is attached
/// in the requesting Window. The file lives until the editor exits.
pub(in crate::app) async fn launch_scrollback_editor_scratchpad(
    text: &str,
    local_factory: &ConnectionFactory,
    local_dojo_id: DojoId,
    config: &AppConfig,
) -> Result<(SplintId, TopologyRevision)> {
    ensure!(
        local_factory.is_local(),
        "scrollback editor scratchpad must launch on the local endpoint"
    );
    let runtime_dir = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .context("XDG_RUNTIME_DIR is required for scrollback editor capture")?;
    let mut editor_argv = resolve_editor_argv(
        config.scrollback_editor.as_deref(),
        env::var_os("VISUAL").as_ref(),
        env::var_os("EDITOR").as_ref(),
    )?;
    let guard = write_capture_file_in(&runtime_dir, text)?;
    editor_argv.push(guard.path().to_string_lossy().into_owned());

    let mut local_conn = local_factory.connect().await?;
    let expected_topology_revision = local_conn.topology_revision().await?;
    let cwd = guard
        .path()
        .parent()
        .map_or_else(|| runtime_dir.clone(), Path::to_path_buf);
    let launch = launch_parameters(cwd, editor_argv, config);
    let Response::SplintStarted {
        splint_id: floating_splint_id,
        incarnation,
        topology_revision,
    } = local_conn
        .request(Request::AddFloatingSplint {
            expected_topology_revision,
            dojo_id: local_dojo_id,
            visible: true,
            rect: FloatingRect::default(),
            launch,
            title: Some("scrollback".to_owned()),
        })
        .await?
    else {
        bail!("splinterd did not start floating scrollback editor pane");
    };

    // Keep the temp file alive until the floating editor pane exits, then remove it.
    let cleanup_factory = local_factory.clone();
    tokio::spawn(async move {
        let _guard = guard;
        let Ok(mut conn) = cleanup_factory.connect().await else {
            return;
        };
        if let Ok(Response::Attached { .. }) = conn
            .request(Request::Attach {
                splint_id: floating_splint_id,
                incarnation: Some(incarnation),
                scrollback_rows: 0,
                omit_images: false,
            })
            .await
        {
            while let Ok(frame) = conn.next_server_frame().await {
                if matches!(
                    frame,
                    splinterm_protocol::ServerFrame::Event {
                        event: splinterm_protocol::SubscriptionEvent::Exited { .. }
                            | splinterm_protocol::SubscriptionEvent::AccessRevoked { .. },
                        ..
                    }
                ) {
                    break;
                }
            }
        }
    });

    Ok((floating_splint_id, topology_revision))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};

    use super::*;

    #[test]
    fn sanitize_strips_ansi_c0_c1_bidi_and_preserves_newline_and_tab() {
        let dirty = "\x1b[31mred\x1b[0m\tcol2\n\x1b]8;;https://example.com\x07link\x1b]8;;\x1b\\\x07\x08\u{0085}\u{202e}ok";
        let clean = sanitize_scrollback_text(dirty);
        assert_eq!(clean, "red\tcol2\nlinkok");
    }

    #[test]
    fn resolve_editor_argv_validates_priority_and_rejects_shell_wrappers() {
        let visual = OsString::from("nvim -R");
        let editor = OsString::from("nano");
        assert_eq!(
            resolve_editor_argv(Some(&["hx".into()]), Some(&visual), Some(&editor)).unwrap(),
            vec!["hx"]
        );
        assert_eq!(
            resolve_editor_argv(None, Some(&visual), Some(&editor)).unwrap(),
            vec!["nvim", "-R"]
        );
        assert_eq!(
            resolve_editor_argv(None, None, Some(&editor)).unwrap(),
            vec!["nano"]
        );
        assert_eq!(resolve_editor_argv(None, None, None).unwrap(), vec!["vi"]);

        // Reject shell metacharacters and `sh -c`.
        assert!(resolve_editor_argv(None, Some(&OsString::from("sh -c 'vim'")), None).is_err());
        assert!(resolve_editor_argv(None, Some(&OsString::from("vim; rm -rf /")), None).is_err());
        assert!(resolve_editor_argv(None, Some(&OsString::from("vim | cat")), None).is_err());
        assert!(
            resolve_editor_argv(Some(&["sh".into(), "-c".into(), "vi".into()]), None, None)
                .is_err()
        );
    }

    #[test]
    fn capture_file_is_0600_exclusive_rejects_symlinks_and_deletes_on_drop() {
        let temp_root = env::temp_dir().join(format!("splinterm-cap-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&temp_root).unwrap();
        let path_copy;
        {
            let guard = write_capture_file_in(&temp_root, "hello\tworld\nline2").unwrap();
            path_copy = guard.path().to_path_buf();
            let meta = fs::symlink_metadata(&path_copy).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
            assert!(meta.is_file());
            let dir_meta = fs::symlink_metadata(path_copy.parent().unwrap()).unwrap();
            assert_eq!(dir_meta.mode() & 0o777, 0o700);
            assert_eq!(
                fs::read_to_string(&path_copy).unwrap(),
                "hello\tworld\nline2"
            );
        }
        assert!(!path_copy.exists(), "capture file must be deleted on drop");

        // Symlinked capture directory must be rejected.
        let symlink_root = env::temp_dir().join(format!("splinterm-cap-sym-{}", Uuid::new_v4()));
        fs::create_dir_all(symlink_root.join("splinterm")).unwrap();
        symlink(&temp_root, symlink_root.join("splinterm/capture")).unwrap();
        assert!(write_capture_file_in(&symlink_root, "hello").is_err());

        let _ = fs::remove_dir_all(&temp_root);
        let _ = fs::remove_dir_all(&symlink_root);
    }

    #[test]
    fn scrollback_resync_retries_are_strictly_bounded() {
        let mut retries = 0usize;
        let mut rev = 10u64;
        for step in 1..=MAX_SCROLLBACK_RESYNC_RETRIES {
            let next = next_scrollback_resync_revision(rev, 3, rev + 1, 3, &mut retries);
            assert_eq!(next, Some(rev + 1));
            assert_eq!(retries, step);
            rev += 1;
        }
        // Further incrementing revisions with unchanged generation must stop cleanly.
        assert_eq!(
            next_scrollback_resync_revision(rev, 3, rev + 1, 3, &mut retries),
            None
        );
        assert_eq!(retries, MAX_SCROLLBACK_RESYNC_RETRIES);

        // Generation change or non-advancing revision also stops immediately.
        let mut fresh = 0usize;
        assert_eq!(
            next_scrollback_resync_revision(10, 3, 11, 4, &mut fresh),
            None
        );
        assert_eq!(
            next_scrollback_resync_revision(10, 3, 10, 3, &mut fresh),
            None
        );
    }
}
