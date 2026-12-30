use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use splinterm_terminal::{
    Hyperlink, NOTIFICATION_MAX_BODY_BYTES, NOTIFICATION_MAX_TITLE_BYTES, OSC7_MAX_BYTES,
    OSC8_MAX_ENTRIES, OSC8_MAX_URI_BYTES, ProgressReport, ProgressState, SemanticPromptEvent,
    SemanticPromptZone, SnapshotRequest, Terminal, TerminalConfig, TerminalEvent,
    TerminalNotification, WorkingDirectory,
};

fn terminal(columns: usize, rows: usize) -> Terminal {
    Terminal::new(columns, rows, TerminalConfig::default())
}

fn snapshot_row_text(row: splinterm_terminal::RowSnapshot<'_>) -> String {
    row.cells()
        .map(|cell| match cell.content() {
            splinterm_terminal::CellSnapshotContent::Scalar(ch) => ch,
            _ => ' ',
        })
        .collect::<String>()
        .trim_end()
        .to_owned()
}

fn all_snapshot_rows(
    terminal: &Terminal,
) -> Vec<(u64, String, Option<splinterm_terminal::SemanticPromptMark>)> {
    let snap = terminal.snapshot(SnapshotRequest {
        max_scrollback_rows: usize::MAX,
    });
    snap.scrollback_rows()
        .chain(snap.visible_rows())
        .map(|row| {
            (
                row.id().unwrap(),
                snapshot_row_text(row),
                row.semantic_prompt(),
            )
        })
        .collect()
}

#[test]
fn isolated_command_finish_damages_the_marked_row() {
    let mut terminal = Terminal::new(8, 2, TerminalConfig::default());
    terminal.advance(b"\x1b]133;C\x07output");
    let before = terminal.revision();
    terminal.advance(b"\x1b]133;D;42\x07");
    assert!(
        terminal
            .updates_since(before)
            .unwrap()
            .updates()
            .any(|update| update.damage().any(|damage| matches!(
                damage,
                splinterm_terminal::TerminalDamage::Rows { start: 0, end: 1 }
                    | splinterm_terminal::TerminalDamage::FullSnapshot
            )))
    );
    assert_eq!(
        terminal.last_command_output_span().unwrap().exit_code,
        Some(42)
    );
}

#[test]
fn osc133_tracks_prompts_scrollback_queries_and_command_output_spans() {
    let mut term = Terminal::new(
        24,
        4,
        TerminalConfig {
            scrollback_lines: 16,
            ..TerminalConfig::default()
        },
    );

    // Command 1: multi-line output with blank line inside.
    term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07echo multi\x1b]133;C\x07\r\n");
    term.advance(b"out-1\r\n\r\nout-2\r\n");
    term.advance(b"\x1b]133;D;0\x07\x1b]133;A\x07$ \x1b]133;B\x07true\x1b]133;C\x07\r\n");
    // Command 2: zero output, non-zero exit code.
    term.advance(b"\x1b]133;D;7\x07\x1b]133;A\x07$ \x1b]133;B\x07printf hi\r\n");
    // Command 3: output without trailing newline.
    term.advance(b"\x1b]133;C\x07hi\x1b]133;D;0\x07\r\n\x1b]133;A\x07$ \x1b]133;B\x07");

    let events: Vec<_> = term.drain_events().collect();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, TerminalEvent::SemanticPrompt { .. }))
            .count(),
        14
    );
    assert_eq!(term.semantic_prompt_state().zone, SemanticPromptZone::Input);
    assert_eq!(term.semantic_prompt_state().last_exit_code, Some(0));

    let prompts = term.prompt_row_ids();
    assert_eq!(prompts.len(), 4);

    // Previous / next navigation across scrollback and visible screen.
    assert_eq!(term.previous_prompt_row(None), Some(prompts[3]));
    assert_eq!(term.previous_prompt_row(Some(prompts[3])), Some(prompts[2]));
    assert_eq!(term.previous_prompt_row(Some(prompts[0])), None);
    assert_eq!(term.next_prompt_row(None), Some(prompts[0]));
    assert_eq!(term.next_prompt_row(Some(prompts[0])), Some(prompts[1]));
    assert_eq!(term.next_prompt_row(Some(prompts[3])), None);
    assert_eq!(term.previous_prompt_row(Some(u64::MAX)), None);
    assert_eq!(term.next_prompt_row(Some(u64::MAX)), None);

    // Command 1 span: out-1, blank, out-2 (3 rows).
    let span1 = term.command_output_span_for_prompt(prompts[0]).unwrap();
    assert_eq!(span1.row_count, 3);
    assert_eq!(span1.exit_code, Some(0));
    assert!(span1.finished);
    assert!(!span1.truncated);

    // Command 2 span: empty output -> None.
    assert_eq!(term.command_output_span_for_prompt(prompts[1]), None);

    // Command 3 span (also last_command_output_span): single row "hi".
    let span3 = term.command_output_span_for_prompt(prompts[2]).unwrap();
    assert_eq!(span3.row_count, 1);
    assert_eq!(span3.start_row_id, span3.end_row_id);
    assert_eq!(span3.exit_code, Some(0));
    assert_eq!(term.last_command_output_span(), Some(span3));

    let rows = all_snapshot_rows(&term);
    let hi_row = rows
        .iter()
        .find(|(id, _, _)| *id == span3.start_row_id)
        .unwrap();
    assert_eq!(hi_row.1, "hi");
}

#[test]
fn osc133_survives_reflow_alt_screen_partial_erase_and_checkpoints() {
    let mut term = Terminal::new(
        16,
        4,
        TerminalConfig {
            scrollback_lines: 16,
            ..TerminalConfig::default()
        },
    );

    // Partial line erase (`\x1b[K`) during prompt editing must preserve prompt_start.
    term.advance(b"\x1b]133;A\x07$ old\x1b[3D\x1b[K\x1b]133;B\x07longcmd\x1b]133;C\x07\r\n");
    // Enter and leave alternate screen mid-command (e.g., vim).
    term.advance(b"\x1b[?1049hALT\x1b[?1049l");
    assert_eq!(
        term.semantic_prompt_state().zone,
        SemanticPromptZone::Output
    );
    term.advance(b"abcdefghij\r\n\x1b]133;D;42\x07\x1b]133;A\x07$ \x1b]133;B\x07");

    // Narrow to trigger soft-wrap reflow of both prompt and output.
    term.resize(6, 6);
    let prompts = term.prompt_row_ids();
    assert_eq!(prompts.len(), 2);
    let narrowed_span = term.last_command_output_span().unwrap();
    assert_eq!(narrowed_span.row_count, 2); // "abcdef" + "ghij"
    assert_eq!(narrowed_span.exit_code, Some(42));
    assert!(narrowed_span.finished);

    // Widen back to rejoin wrapped lines.
    term.resize(20, 6);
    let widened_prompts = term.prompt_row_ids();
    assert_eq!(widened_prompts.len(), 2);
    let widened_span = term.last_command_output_span().unwrap();
    assert_eq!(widened_span.row_count, 1);
    assert_eq!(widened_span.exit_code, Some(42));

    // Checkpoint roundtrip preserves prompt marks, state, and queries.
    term.drain_events().for_each(drop);
    let checkpoint = term.encode_checkpoint().unwrap();
    let restored = Terminal::restore_checkpoint(
        &checkpoint,
        TerminalConfig {
            scrollback_lines: 16,
            ..TerminalConfig::default()
        },
    )
    .unwrap();
    assert_eq!(restored.encode_checkpoint().unwrap(), checkpoint);
    assert_eq!(restored.prompt_row_ids(), widened_prompts);
    assert_eq!(restored.last_command_output_span(), Some(widened_span));
    assert_eq!(
        restored.semantic_prompt_state(),
        term.semantic_prompt_state()
    );
}

#[test]
fn osc133_in_progress_and_truncated_scrollback_spans_and_reset() {
    let mut term = Terminal::new(
        16,
        3,
        TerminalConfig {
            scrollback_lines: 4,
            ..TerminalConfig::default()
        },
    );
    term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07run\x1b]133;C\x07\r\n");
    term.advance(b"line1\r\nline2\r\n");
    let running = term.last_command_output_span().unwrap();
    assert!(!running.finished);
    assert_eq!(running.row_count, 2);
    assert_eq!(running.exit_code, None);

    // Flood past circular scrollback capacity so `133;C` scrolls off.
    for i in 0..16 {
        term.advance(format!("row-{i}\r\n").as_bytes());
    }
    term.advance(b"\x1b]133;D;1\x07");
    let truncated = term.last_command_output_span().unwrap();
    assert!(truncated.finished);
    assert!(truncated.truncated);
    assert_eq!(truncated.exit_code, Some(1));
    assert!(truncated.row_count >= 1);

    // Full reset clears prompt metadata and state.
    term.advance(b"\x1bc");
    assert!(term.prompt_row_ids().is_empty());
    assert_eq!(term.last_command_output_span(), None);
    assert_eq!(term.semantic_prompt_state().zone, SemanticPromptZone::None);
    assert_eq!(term.semantic_prompt_state().last_exit_code, None);
}

#[test]
fn osc7_cwd_percent_decodes_validates_and_roundtrips_checkpoints() {
    let mut term = terminal(16, 2);
    assert_eq!(term.cwd(), None);

    term.advance(b"\x1b]7;file://devbox/home/user/my%20repo/%E4%BD%9C%E6%A5%AD\x1b\\");
    let expected = WorkingDirectory {
        host: Some("devbox".to_owned()),
        path: "/home/user/my repo/作業".to_owned(),
    };
    assert_eq!(term.cwd(), Some(&expected));
    assert_eq!(
        term.snapshot(SnapshotRequest::default()).cwd(),
        Some(&expected)
    );
    assert_eq!(
        term.drain_events().collect::<Vec<_>>(),
        vec![TerminalEvent::CwdChanged(expected.clone())]
    );

    // Hostile/malformed OSC 7 payloads are ignored and do not overwrite valid CWD.
    for bad in [
        b"\x1b]7;http://example.com/a\x07".as_slice(),
        b"\x1b]7;file://hostonly\x07",
        b"\x1b]7;file:///tmp/nul%00byte\x07",
        b"\x1b]7;file:///tmp/esc%1b[31m\x07",
        b"\x1b]7;file:///tmp/bad%ZZ\x07",
        b"\x1b]7;file:///tmp/c1%c2%9b\x07",
        b"\x1b]7;file:///tmp/\xe2\x80\xaebidi\x07",
    ] {
        term.advance(bad);
        assert_eq!(term.cwd(), Some(&expected));
        assert!(term.drain_events().next().is_none());
    }

    // Oversized OSC 7 with large osc_limit is still rejected by OSC7_MAX_BYTES.
    let mut large = Terminal::new(
        8,
        2,
        TerminalConfig {
            osc_limit: OSC7_MAX_BYTES * 2,
            ..TerminalConfig::default()
        },
    );
    let mut huge_osc7 = b"\x1b]7;file:///".to_vec();
    huge_osc7.extend(std::iter::repeat_n(b'a', OSC7_MAX_BYTES));
    huge_osc7.push(0x07);
    large.advance(&huge_osc7);
    assert_eq!(large.cwd(), None);

    // Checkpoint roundtrip preserves CWD.
    let bytes = term.encode_checkpoint().unwrap();
    let restored = Terminal::restore_checkpoint(&bytes, TerminalConfig::default()).unwrap();
    assert_eq!(restored.cwd(), Some(&expected));

    // Reset clears CWD.
    term.advance(b"\x1bc");
    assert_eq!(term.cwd(), None);
}

#[test]
fn osc8_hyperlinks_attach_to_cells_survive_sgr_reflow_checkpoints_and_clear_cleanly() {
    let mut term = terminal(12, 3);
    term.advance(b"\x1b]8;id=doc;https://example.com/a\x07hi\x1b[0m \xe7\x95\x8c\x1b]8;;\x07plain");

    // SGR 0 must NOT break the active hyperlink; wide char leader + spacer share link.
    let snap = term.snapshot(SnapshotRequest::default());
    let cells: Vec<_> = snap.visible_rows().next().unwrap().cells().collect();
    let link = Hyperlink {
        id: Some("doc".to_owned()),
        uri: "https://example.com/a".to_owned(),
    };
    for (col, cell) in cells.iter().enumerate().take(5) {
        assert_eq!(cell.hyperlink(), Some(&link), "col {col}");
    }
    assert_eq!(cells[5].hyperlink(), None);
    assert_eq!(term.hyperlink_count(), 1);
    assert_eq!(term.active_hyperlink(), None);

    // Checkpoint preserves hyperlinks even mid-open link.
    term.advance(b"\r\n\x1b]8;;https://open.example\x07op");
    assert!(term.active_hyperlink().is_some());
    let checkpoint = term.encode_checkpoint().unwrap();
    let mut restored =
        Terminal::restore_checkpoint(&checkpoint, TerminalConfig::default()).unwrap();
    assert_eq!(restored.encode_checkpoint().unwrap(), checkpoint);
    assert_eq!(restored.hyperlink_count(), 2);
    assert_eq!(restored.active_hyperlink(), term.active_hyperlink());
    restored.advance(b"en\x1b]8;;\x07");
    let row1_cells: Vec<_> = restored
        .snapshot(SnapshotRequest::default())
        .visible_rows()
        .nth(1)
        .unwrap()
        .cells()
        .collect();
    assert_eq!(
        row1_cells[3].hyperlink().map(|h| h.uri.as_str()),
        Some("https://open.example")
    );

    // Resize clears unclosed active_hyperlink while preserving surviving cell links.
    term.resize(4, 4);
    assert_eq!(term.active_hyperlink(), None);
    assert_eq!(term.hyperlink_count(), 2);

    // Alt-screen enter/leave clears active link and reclaims alt-screen links.
    term.advance(b"\x1b[?1049h\x1b]8;;https://alt.example\x07ALT");
    assert_eq!(term.hyperlink_count(), 3);
    term.advance(b"\x1b[?1049l");
    assert_eq!(term.active_hyperlink(), None);
    assert_eq!(term.hyperlink_count(), 2);

    // Invalid/oversized OSC 8 closes active link and allocates nothing.
    term.advance(b"\x1b]8;;https://good.example\x07");
    assert!(term.active_hyperlink().is_some());
    let oversized = format!(
        "\x1b]8;;https://example.com/{}\x07",
        "x".repeat(OSC8_MAX_URI_BYTES)
    );
    term.advance(oversized.as_bytes());
    assert_eq!(term.active_hyperlink(), None);

    // Reset clears all hyperlinks.
    term.advance(b"\x1bc");
    assert_eq!(term.hyperlink_count(), 0);
    assert_eq!(term.active_hyperlink(), None);
}

#[test]
fn osc8_table_is_strictly_bounded_under_hostile_spam_and_checkpoints_cleanly() {
    let mut term = Terminal::new(
        80,
        24,
        TerminalConfig {
            scrollback_lines: 64,
            ..TerminalConfig::default()
        },
    );

    // 1. Zero-cell spam: opening thousands of links without printing reclaims immediately.
    for i in 0..(OSC8_MAX_ENTRIES * 3) {
        term.advance(format!("\x1b]8;;https://spam.invalid/{i}\x07").as_bytes());
    }
    term.advance(b"\x1b]8;;\x07");
    assert_eq!(term.hyperlink_count(), 0);

    // 2. Printed-cell spam: printing 1 char per unique link caps strictly at OSC8_MAX_ENTRIES.
    for i in 0..(OSC8_MAX_ENTRIES + 250) {
        term.advance(format!("\x1b]8;;https://live.invalid/{i}\x07x").as_bytes());
    }
    term.advance(b"\x1b]8;;\x07");
    assert!(term.hyperlink_count() <= OSC8_MAX_ENTRIES);

    // Even with evicted IDs still sitting in older cells, snapshots never return dangling IDs
    // and checkpoint roundtrips cleanly & idempotently.
    let snap = term.snapshot(SnapshotRequest {
        max_scrollback_rows: 100,
    });
    for row in snap.scrollback_rows().chain(snap.visible_rows()) {
        for cell in row.cells() {
            if let Some(id) = cell.hyperlink_id() {
                assert!(snap.hyperlink(id).is_some());
                assert!(cell.hyperlink().is_some());
            } else {
                assert!(cell.hyperlink().is_none());
            }
        }
    }
    let bytes = term.encode_checkpoint().unwrap();
    let restored = Terminal::restore_checkpoint(
        &bytes,
        TerminalConfig {
            scrollback_lines: 64,
            ..TerminalConfig::default()
        },
    )
    .unwrap();
    assert_eq!(restored.encode_checkpoint().unwrap(), bytes);
    assert!(restored.hyperlink_count() <= OSC8_MAX_ENTRIES);
}

#[test]
fn osc9_progress_and_notifications_osc9_99_777_sanitize_and_bound() {
    let mut term = terminal(16, 2);

    // OSC 9;4 progress bar transitions + clamping.
    term.advance(
        b"\x1b]9;4;1;150\x07\x1b]9;4;4\x07\x1b]9;4;2;35\x07\x1b]9;4;3;99\x07\x1b]9;4;0\x07",
    );
    assert_eq!(
        term.drain_events().collect::<Vec<_>>(),
        vec![
            TerminalEvent::ProgressChanged(ProgressReport {
                state: ProgressState::Normal,
                progress: Some(100),
            }),
            TerminalEvent::ProgressChanged(ProgressReport {
                state: ProgressState::Paused,
                progress: Some(100),
            }),
            TerminalEvent::ProgressChanged(ProgressReport {
                state: ProgressState::Error,
                progress: Some(35),
            }),
            TerminalEvent::ProgressChanged(ProgressReport {
                state: ProgressState::Indeterminate,
                progress: None,
            }),
            TerminalEvent::ProgressChanged(ProgressReport {
                state: ProgressState::Hidden,
                progress: None,
            }),
        ]
    );
    assert_eq!(term.progress(), ProgressReport::default());

    // Malformed `9;4` must NOT fall through into an OSC 9 notification.
    term.advance(b"\x1b]9;4\x07\x1b]9;4;99;10\x07\x1b]9;4;1;abc\x07");
    assert!(term.drain_events().next().is_none());

    // OSC 9 notification.
    term.advance(b"\x1b]9;Build finished\xc2\x9b\x07");
    // OSC 777 notification with semicolons in body.
    term.advance(b"\x1b]777;notify;Deploy;step 1; step 2\x1b\\");
    // OSC 99 single-part + multi-part with base64-encoded control characters.
    let nasty_b64 = BASE64_STANDARD.encode("line1\x1b[31m\x00\nline2\u{202e}");
    term.advance(b"\x1b]99;;Quick alert\x07");
    term.advance(b"\x1b]99;i=n1:d=0:p=title;Job\x07");
    term.advance(format!("\x1b]99;i=n1:d=1:p=body:e=1;{nasty_b64}\x1b\\").as_bytes());

    let events: Vec<_> = term.drain_events().collect();
    assert_eq!(
        events,
        vec![
            TerminalEvent::Notification(TerminalNotification {
                title: String::new(),
                body: "Build finished".to_owned(),
            }),
            TerminalEvent::Notification(TerminalNotification {
                title: "Deploy".to_owned(),
                body: "step 1; step 2".to_owned(),
            }),
            TerminalEvent::Notification(TerminalNotification {
                title: "Quick alert".to_owned(),
                body: String::new(),
            }),
            TerminalEvent::Notification(TerminalNotification {
                title: "Job".to_owned(),
                body: "line1[31m line2".to_owned(),
            }),
        ]
    );

    // Oversized title and body are strictly truncated.
    let long_title = "T".repeat(NOTIFICATION_MAX_TITLE_BYTES + 100);
    let long_body = "B".repeat(NOTIFICATION_MAX_BODY_BYTES + 100);
    term.advance(format!("\x1b]777;notify;{long_title};{long_body}\x07").as_bytes());
    let Some(TerminalEvent::Notification(notif)) = term.drain_events().next() else {
        panic!("expected notification");
    };
    assert_eq!(notif.title.len(), NOTIFICATION_MAX_TITLE_BYTES);
    assert_eq!(notif.body.len(), NOTIFICATION_MAX_BODY_BYTES);

    // Progress persists across checkpoints and clears on RIS.
    term.advance(b"\x1b]9;4;1;60\x07");
    let checkpoint = term.encode_checkpoint().unwrap();
    let restored = Terminal::restore_checkpoint(&checkpoint, TerminalConfig::default()).unwrap();
    assert_eq!(
        restored.progress(),
        ProgressReport {
            state: ProgressState::Normal,
            progress: Some(60),
        }
    );
    assert_eq!(
        restored.snapshot(SnapshotRequest::default()).progress(),
        restored.progress()
    );
    term.advance(b"\x1bc");
    assert_eq!(term.progress(), ProgressReport::default());
}

#[test]
fn every_byte_split_of_modern_osc_sequences_matches_whole_and_checkpoints_identically() {
    let input = concat!(
        "\x1b]7;file://box/tmp/a%20b\x07",
        "\x1b]133;A\x07$ \x1b]133;B\x07cmd\x1b]133;C\x07\r\n",
        "\x1b]8;id=1;https://example.com\x07link\x1b]8;;\x07\r\n",
        "\x1b]9;4;1;50\x07",
        "\x1b]99;i=k:d=0:p=title;Hi\x07\x1b]99;i=k:d=1:p=body;There\x07",
        "\x1b]133;D;0\x07"
    )
    .as_bytes();

    let mut expected = terminal(16, 4);
    expected.advance(input);
    let expected_events: Vec<_> = expected.drain_events().collect();
    let expected_ckpt = expected.encode_checkpoint().unwrap();

    for split in 0..=input.len() {
        let mut actual = terminal(16, 4);
        actual.advance(&input[..split]);
        let mut events: Vec<_> = actual.drain_events().collect();
        let ckpt = actual.encode_checkpoint().unwrap();
        let mut restored = Terminal::restore_checkpoint(&ckpt, TerminalConfig::default()).unwrap();
        restored.advance(&input[split..]);
        events.extend(restored.drain_events());
        assert_eq!(events, expected_events, "split {split}");
        assert_eq!(
            restored.encode_checkpoint().unwrap(),
            expected_ckpt,
            "split {split}"
        );
    }
}

#[test]
fn osc133_reflow_preserves_output_span_when_d_lands_on_wrapped_output_row() {
    let mut term = Terminal::new(
        16,
        4,
        TerminalConfig {
            scrollback_lines: 16,
            ..TerminalConfig::default()
        },
    );
    // `133;C` ends on prompt row 0, output has no trailing newline on row 1,
    // and `133;D;0` lands on row 1 itself.
    term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07printf\x1b]133;C\x07\r\n");
    term.advance(b"abcdefghij\x1b]133;D;0\x07\r\n\x1b]133;A\x07$ \x1b]133;B\x07");

    let initial_prompt = term.prompt_row_ids()[0];
    let initial_span = term.last_command_output_span().unwrap();
    assert_eq!(initial_span.row_count, 1);
    assert_eq!(
        term.command_output_span_for_prompt(initial_prompt),
        Some(initial_span)
    );

    // Narrow to width 6: "abcdefghij" wraps into "abcdef" + "ghij".
    // Both wrapped rows must remain in the command output span.
    term.resize(6, 6);
    let narrowed_prompt = term.prompt_row_ids()[0];
    let narrowed_span = term.last_command_output_span().unwrap();
    assert_eq!(narrowed_span.row_count, 2);
    assert_eq!(narrowed_span.exit_code, Some(0));
    assert!(narrowed_span.finished);
    assert!(!narrowed_span.truncated);
    assert_eq!(
        term.command_output_span_for_prompt(narrowed_prompt),
        Some(narrowed_span)
    );
    let rows = all_snapshot_rows(&term);
    let start_pos = rows
        .iter()
        .position(|(id, _, _)| *id == narrowed_span.start_row_id)
        .unwrap();
    let end_pos = rows
        .iter()
        .position(|(id, _, _)| *id == narrowed_span.end_row_id)
        .unwrap();
    assert_eq!(rows[start_pos].1, "abcdef");
    assert_eq!(rows[end_pos].1, "ghij");

    // Widen back: wrapped rows rejoin into 1 output row.
    term.resize(20, 6);
    let widened_span = term.last_command_output_span().unwrap();
    assert_eq!(widened_span.row_count, 1);
    assert_eq!(widened_span.exit_code, Some(0));
}

#[test]
fn osc133_aborted_prompt_without_c_does_not_misattribute_prior_command_output() {
    let mut term = Terminal::new(
        24,
        6,
        TerminalConfig {
            scrollback_lines: 16,
            ..TerminalConfig::default()
        },
    );
    // Command 1 runs normally.
    term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07echo hi\x1b]133;C\x07\r\nhi\r\n\x1b]133;D;0\x07");
    let cmd1_prompt = term.prompt_row_ids()[0];
    let cmd1_span = term.last_command_output_span().unwrap();
    assert_eq!(cmd1_span.row_count, 1);
    assert_eq!(cmd1_span.exit_code, Some(0));

    // Command 2 aborts on a new line (`133;D;130` without `133;C`, e.g. Ctrl+C).
    term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07^C\r\n\x1b]133;D;130\x07");
    assert_eq!(term.last_command_output_span(), None);
    // Prior command's own span remains intact when queried by prompt.
    assert_eq!(
        term.command_output_span_for_prompt(cmd1_prompt),
        Some(cmd1_span)
    );

    // Command 3 aborts on the SAME prompt line without a newline (`133;A ... 133;B ... 133;D;130`).
    term.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07^C\x1b]133;D;130\x07");
    assert_eq!(term.last_command_output_span(), None);

    // Checkpoint roundtrip preserves the aborted-prompt distinction.
    term.drain_events().for_each(drop);
    let checkpoint = term.encode_checkpoint().unwrap();
    let restored = Terminal::restore_checkpoint(
        &checkpoint,
        TerminalConfig {
            scrollback_lines: 16,
            ..TerminalConfig::default()
        },
    )
    .unwrap();
    assert_eq!(restored.last_command_output_span(), None);
    assert_eq!(
        restored.command_output_span_for_prompt(cmd1_prompt),
        Some(cmd1_span)
    );
}

#[test]
fn semantic_prompt_event_carries_exit_code_and_row_id() {
    let mut ev_term = terminal(8, 2);
    ev_term.advance(b"\x1b]133;D;9\x07");
    let expected_row = ev_term.cursor_row_id();
    assert_eq!(
        ev_term.drain_events().next(),
        Some(TerminalEvent::SemanticPrompt {
            mark: SemanticPromptEvent::CommandFinished { exit_code: Some(9) },
            row_id: expected_row,
        })
    );
}
