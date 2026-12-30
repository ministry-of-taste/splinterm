use splinterm_terminal::{
    CheckpointError, ImageAlphaMode, ImageLimits, ImageRetention, ImageSourceFormat,
    MAX_TERMINAL_CHECKPOINT_BYTES, MAX_TERMINAL_STATE_CHECKPOINT_BYTES, NewImageContent,
    SharedImageBudget, SharedKittyUploadBudget, SnapshotRequest, Terminal, TerminalConfig,
    TerminalEvent,
};

fn terminal() -> (Terminal, TerminalConfig) {
    let config = TerminalConfig::default();
    (Terminal::new(12, 4, config.clone()), config)
}

#[test]
fn canonical_round_trip_preserves_state_and_pending_replies() {
    let (mut original, config) = terminal();
    original.advance(
        b"one\r\ntwo\r\nthree\r\nfour\r\nfive\x1b[2;4r\x1b[3;1H\x1b[1;3;4:3m\x1b]2;checkpoint-title\x07\x1b[6n",
    );
    original.advance("e\u{301}".as_bytes());

    let bytes = original.encode_checkpoint().unwrap();
    assert_eq!(
        Terminal::validate_checkpoint_encoding(&bytes).unwrap(),
        splinterm_terminal::TERMINAL_CHECKPOINT_SCHEMA_V3
    );
    assert!(bytes.len() < MAX_TERMINAL_CHECKPOINT_BYTES);
    let mut restored = Terminal::restore_checkpoint(&bytes, config).unwrap();
    assert_eq!(restored.encode_checkpoint().unwrap(), bytes);
    assert_eq!(restored.revision(), original.revision());
    assert_eq!(
        restored.drain_events().collect::<Vec<_>>(),
        original.drain_events().collect::<Vec<_>>()
    );
    assert_eq!(
        restored.encode_checkpoint().unwrap(),
        original.encode_checkpoint().unwrap()
    );

    let request = SnapshotRequest {
        max_scrollback_rows: 32,
    };
    assert_eq!(
        format!("{:?}", restored.snapshot(request)),
        format!("{:?}", original.snapshot(request))
    );
}

#[test]
fn handoff_restore_reconstructs_encoded_limits_with_exact_shared_budgets() {
    let image_budget = SharedImageBudget::new(4 * 1024 * 1024);
    let kitty_budget = SharedKittyUploadBudget::new(2 * 1024 * 1024);
    let config = TerminalConfig {
        scrollback_lines: 77,
        osc_limit: 8_192,
        shared_image_budget: Some(image_budget.clone()),
        shared_kitty_upload_budget: Some(kitty_budget.clone()),
        ..TerminalConfig::default()
    };
    let mut original = Terminal::new(12, 4, config);
    original.set_cell_pixel_size(8, 16);
    original.advance(b"handoff-config\r\n");
    let bytes = original.encode_checkpoint().unwrap();

    let restored =
        Terminal::restore_handoff_checkpoint(&bytes, image_budget.clone(), kitty_budget.clone())
            .unwrap();
    assert_eq!(restored.encode_checkpoint().unwrap(), bytes);
    assert_eq!(restored.cell_pixel_size(), Some((8, 16)));
    assert_eq!(restored.revision(), original.revision());
    assert!(matches!(
        Terminal::restore_handoff_checkpoint(
            &bytes,
            SharedImageBudget::new(image_budget.limit() + 1),
            kitty_budget.clone(),
        ),
        Err(CheckpointError::IncompatibleConfig)
    ));
    assert!(matches!(
        Terminal::restore_handoff_checkpoint(
            &bytes,
            image_budget.clone(),
            SharedKittyUploadBudget::new(kitty_budget.limit() + 1),
        ),
        Err(CheckpointError::IncompatibleConfig)
    ));

    // A checkpoint without shared-budget evidence cannot be bound to the
    // receiving generation's process-wide budgets.
    let (unbudgeted, _) = terminal();
    let unbudgeted = unbudgeted.encode_checkpoint().unwrap();
    assert!(matches!(
        Terminal::restore_handoff_checkpoint(&unbudgeted, image_budget, kitty_budget),
        Err(CheckpointError::IncompatibleConfig)
    ));
}

#[test]
fn every_supported_byte_split_continues_identically() {
    let fixtures: &[&[u8]] = &[
        "plain-\u{00e9}-e\u{301}-\u{754c}".as_bytes(),
        b"\x1b[1;3;4:3;38:2::12:34:56mstyled\x1b[0m",
        b"\x1b]2;split-title\x1b\\after",
        // C1 ST (0x9c) is also a UTF-8 continuation byte: U+4F5C is e4 bd 9c.
        b"\x1b]2;\xe4\xbd\x9c\xe6\xa5\xad\x9cafter",
        b"\x1b]4;7;rgb:12/34/56\x07palette",
        b"\x1bP1;2;3zignored-dcs\x1b\\done",
        b"\x1b_ignored-apc\x1b\\done",
        b"\x1b[?1049halt\x1b[?1049lback",
        b"\x1b[3;8H\x1b[6nquery",
        // More colon subparameters than the parser keeps.
        b"\x1b[4:1:1:1:1:1:1:1:1:1:1:1:1:1:1:1:1:1:1:1mover",
    ];

    for fixture in fixtures {
        for split in 0..=fixture.len() {
            let (mut uninterrupted, config) = terminal();
            uninterrupted.advance(&fixture[..split]);
            let prefix_events = uninterrupted.drain_events().collect::<Vec<_>>();
            let checkpoint = uninterrupted.encode_checkpoint().unwrap_or_else(|error| {
                panic!("fixture {fixture:?} split {split} failed capture: {error}")
            });
            let mut restored = Terminal::restore_checkpoint(&checkpoint, config).unwrap();
            assert_eq!(restored.drain_events().count(), 0);

            uninterrupted.advance(&fixture[split..]);
            restored.advance(&fixture[split..]);
            let uninterrupted_events = uninterrupted.drain_events().collect::<Vec<_>>();
            let restored_events = restored.drain_events().collect::<Vec<_>>();
            assert_eq!(restored_events, uninterrupted_events, "split {split}");
            assert_eq!(
                restored.encode_checkpoint().unwrap(),
                uninterrupted.encode_checkpoint().unwrap(),
                "split {split}, prefix events {prefix_events:?}"
            );
            assert_eq!(restored.revision(), uninterrupted.revision());
        }
    }
}

#[test]
fn malformed_noncanonical_corrupt_and_oversized_inputs_fail_closed() {
    let (terminal, config) = terminal();
    let bytes = terminal.encode_checkpoint().unwrap();

    for length in [0, 1, bytes.len() / 4, bytes.len() / 2, bytes.len() - 1] {
        assert!(Terminal::restore_checkpoint(&bytes[..length], config.clone()).is_err());
    }
    let mut whitespace = bytes.clone();
    whitespace.push(b'\n');
    assert!(matches!(
        Terminal::restore_checkpoint(&whitespace, config.clone()),
        Err(CheckpointError::NonCanonical)
    ));
    for index in (0..bytes.len()).step_by(64) {
        let mut corrupt = bytes.clone();
        corrupt[index] ^= 1;
        assert!(
            Terminal::restore_checkpoint(&corrupt, config.clone()).is_err(),
            "corrupt byte {index}"
        );
    }
    let marker = b"\"rows\":[";
    let start = bytes
        .windows(marker.len())
        .position(|window| window == marker)
        .unwrap()
        + marker.len();
    let mut excessive_rows = Vec::with_capacity(bytes.len() + 5_500_005);
    excessive_rows.extend_from_slice(&bytes[..start]);
    excessive_rows.extend_from_slice("null,".repeat(1_100_000).as_bytes());
    excessive_rows.extend_from_slice(&bytes[start..]);
    assert!(matches!(
        Terminal::restore_checkpoint(&excessive_rows, config.clone()),
        Err(CheckpointError::Encoding(_))
    ));
    assert!(matches!(
        Terminal::restore_checkpoint(&vec![b'x'; MAX_TERMINAL_CHECKPOINT_BYTES + 1], config),
        Err(CheckpointError::TooLarge)
    ));
}

#[test]
fn compressed_wide_rows_fail_before_expanding_past_the_cell_budget() {
    let (terminal, config) = terminal();
    let bytes = terminal.encode_checkpoint().unwrap();
    let text = String::from_utf8(bytes).unwrap();
    // A blank row packs one cell; widening its declared length to the
    // 65,536-column row maximum keeps it a few dozen bytes on the wire.
    let row_start = text.find("{\"cells\":[12,").unwrap();
    let row_end = row_start + text[row_start..].find('}').unwrap() + 1;
    let wide_row = text[row_start..row_end].replacen("[12,", "[65536,", 1);
    // 1,100 such rows would expand to about 1.7 GiB of cells, past the
    // aggregate budget, while the whole input stays near 80 KiB. Decoding
    // precedes the canonical and digest checks, so neither is needed to reach it.
    let marker = "\"rows\":[";
    let insert = text.find(marker).unwrap() + marker.len();
    let mut crafted = String::with_capacity(text.len() + 1_100 * (wide_row.len() + 1));
    crafted.push_str(&text[..insert]);
    for _ in 0..1_100 {
        crafted.push_str(&wide_row);
        crafted.push(',');
    }
    crafted.push_str(&text[insert..]);
    assert!(crafted.len() < 128 * 1024);

    let started = std::time::Instant::now();
    let result = Terminal::restore_checkpoint(crafted.as_bytes(), config);
    let elapsed = started.elapsed();
    match result {
        Err(CheckpointError::Encoding(error)) => {
            assert!(
                error.to_string().contains("aggregate cell budget"),
                "{error}"
            );
        }
        Err(other) => panic!("expected a cell-budget decode error, got {other:?}"),
        Ok(_) => panic!("a checkpoint past the cell budget restored"),
    }
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "rejection took {elapsed:?}"
    );
}

#[test]
fn configuration_drift_and_unsupported_runtime_state_are_rejected() {
    let (baseline, mut changed_config) = terminal();
    let bytes = baseline.encode_checkpoint().unwrap();
    changed_config.osc_limit += 1;
    assert!(matches!(
        Terminal::restore_checkpoint(&bytes, changed_config),
        Err(CheckpointError::IncompatibleConfig)
    ));

    for prefix in [
        b"\x1b[?2026h".as_slice(),
        b"\x1bPq".as_slice(),
        b"\x1b_Ga=T,f=24,s=1,v=1;".as_slice(),
        b"\x1b]1337;File=name=x:".as_slice(),
    ] {
        let (mut active, _) = terminal();
        active.advance(prefix);
        assert!(matches!(
            active.encode_checkpoint(),
            Err(CheckpointError::UnsupportedState)
        ));
    }

    let (mut unsupported_event, _) = terminal();
    unsupported_event.advance(b"\x1bPzunsupported\x1b\\");
    assert!(matches!(
        unsupported_event.encode_checkpoint(),
        Err(CheckpointError::UnsupportedState)
    ));
}

#[test]
fn oversized_queued_title_event_fails_capture() {
    let oversized_title = "x".repeat(64 * 1024 + 1);
    let config = TerminalConfig {
        osc_limit: oversized_title.len() + 16,
        ..TerminalConfig::default()
    };
    let mut terminal = Terminal::new(4, 2, config);
    terminal.advance(format!("\x1b]2;{oversized_title}\x07\x1b]2;short\x07").as_bytes());

    assert!(matches!(
        terminal.encode_checkpoint(),
        Err(CheckpointError::InvalidState)
    ));
}

#[test]
fn shared_runtime_budgets_are_rebound_from_matching_restore_config() {
    let config = TerminalConfig {
        shared_image_budget: Some(SharedImageBudget::new(1024)),
        shared_kitty_upload_budget: Some(SharedKittyUploadBudget::new(1024)),
        ..TerminalConfig::default()
    };
    let mut original = Terminal::new(6, 2, config.clone());
    original.advance(b"budgeted-text");
    let bytes = original.encode_checkpoint().unwrap();
    let restored = Terminal::restore_checkpoint(&bytes, config.clone()).unwrap();
    assert_eq!(restored.encode_checkpoint().unwrap(), bytes);

    let changed_limits = TerminalConfig {
        shared_image_budget: Some(SharedImageBudget::new(2048)),
        shared_kitty_upload_budget: Some(SharedKittyUploadBudget::new(2048)),
        ..config
    };
    assert!(matches!(
        Terminal::restore_checkpoint(&bytes, changed_limits),
        Err(CheckpointError::IncompatibleConfig)
    ));
}

#[test]
fn active_image_transfers_and_event_overflow_remain_explicitly_unsupported() {
    for prefix in [
        b"\x1bPq".as_slice(),
        b"\x1b_Ga=T,f=24,s=1,v=1;".as_slice(),
        b"\x1b]1337;File=name=x:".as_slice(),
    ] {
        let (mut active, _) = terminal();
        active.advance(prefix);
        assert!(matches!(
            active.encode_checkpoint(),
            Err(CheckpointError::UnsupportedState)
        ));
    }

    let overflow_config = TerminalConfig {
        event_limit: 1,
        ..TerminalConfig::default()
    };
    let mut overflow = Terminal::new(4, 2, overflow_config);
    overflow.advance(b"\x07\x07");
    assert!(matches!(
        overflow.encode_checkpoint(),
        Err(CheckpointError::UnsupportedState)
    ));
}

#[test]
fn completed_images_and_kitty_mappings_round_trip_and_continue() {
    let (mut original, config) = terminal();
    original.set_cell_pixel_size(2, 2);
    original.advance(b"\x1b_Ga=t,f=32,s=1,v=1,i=7;/wAA/w==\x1b\\");
    original.advance(b"\x1b[?1049h");
    original.advance(b"\x1b_Ga=t,f=32,s=1,v=1,i=8;AP8A/w==\x1b\\");
    let _ = original.drain_events().count();

    let checkpoint = original.encode_checkpoint().unwrap();
    let mut restored = Terminal::restore_checkpoint(&checkpoint, config).unwrap();
    assert_eq!(restored.encode_checkpoint().unwrap(), checkpoint);
    assert_eq!(
        format!("{:?}", restored.snapshot(SnapshotRequest::default())),
        format!("{:?}", original.snapshot(SnapshotRequest::default()))
    );

    for continuation in [
        b"\x1b_Ga=p,i=8,p=9,C=1\x1b\\".as_slice(),
        b"\x1b[?1049l".as_slice(),
        b"\x1b_Ga=p,i=7,p=10,C=1\x1b\\".as_slice(),
    ] {
        original.advance(continuation);
        restored.advance(continuation);
    }
    assert_eq!(
        restored.drain_events().collect::<Vec<_>>(),
        original.drain_events().collect::<Vec<_>>()
    );
    assert_eq!(
        restored.encode_checkpoint().unwrap(),
        original.encode_checkpoint().unwrap()
    );
}

#[test]
fn every_completed_image_source_format_round_trips_across_screens() {
    let (mut original, config) = terminal();
    let formats = [
        ImageSourceFormat::Sixel,
        ImageSourceFormat::KittyRgb,
        ImageSourceFormat::KittyRgba,
        ImageSourceFormat::KittyPng,
        ImageSourceFormat::Iterm2,
    ];
    for (index, source_format) in formats.into_iter().enumerate() {
        if index == 3 {
            original.advance(b"\x1b[?1049h");
        }
        let channel = u8::try_from(index).unwrap();
        original
            .insert_image_content(NewImageContent {
                width: 1,
                height: 1,
                source_format,
                alpha_mode: ImageAlphaMode::Premultiplied,
                pixels: &[channel, channel, channel, channel],
                retention: ImageRetention::ExplicitDelete,
            })
            .unwrap();
    }
    let checkpoint = original.encode_checkpoint().unwrap();
    let restored = Terminal::restore_checkpoint(&checkpoint, config).unwrap();
    assert_eq!(restored.encode_checkpoint().unwrap(), checkpoint);
}

#[test]
fn completed_sixel_checkpoint_preserves_pixels_anchor_and_text_continuation() {
    let (mut original, config) = terminal();
    original.set_cell_pixel_size(1, 6);
    original.advance(b"\x1bP7;0;0q\"1;1;1;6#2~\x1b\\");
    let checkpoint = original.encode_checkpoint().unwrap();
    let mut restored = Terminal::restore_checkpoint(&checkpoint, config).unwrap();
    assert_eq!(restored.encode_checkpoint().unwrap(), checkpoint);

    original.advance(b"X");
    restored.advance(b"X");
    assert_eq!(
        restored.encode_checkpoint().unwrap(),
        original.encode_checkpoint().unwrap()
    );
}

#[test]
fn image_restore_rebinds_and_rolls_back_shared_budget_reservations() {
    let source_budget = SharedImageBudget::new(8);
    let source_config = TerminalConfig {
        shared_image_budget: Some(source_budget),
        ..TerminalConfig::default()
    };
    let mut source = Terminal::new(4, 2, source_config.clone());
    for pixel in [[0, 0, 0, 0], [1, 2, 3, 4]] {
        source
            .insert_image_content(NewImageContent {
                width: 1,
                height: 1,
                source_format: ImageSourceFormat::KittyRgba,
                alpha_mode: ImageAlphaMode::Premultiplied,
                pixels: &pixel,
                retention: ImageRetention::ExplicitDelete,
            })
            .unwrap();
    }
    let bytes = source.encode_checkpoint().unwrap();

    let target_budget = SharedImageBudget::new(8);
    let target_config = TerminalConfig {
        shared_image_budget: Some(target_budget.clone()),
        ..TerminalConfig::default()
    };
    let restored = Terminal::restore_checkpoint(&bytes, target_config.clone()).unwrap();
    assert_eq!(target_budget.metrics().content_bytes, 8);
    assert_eq!(restored.encode_checkpoint().unwrap(), bytes);
    drop(restored);
    assert_eq!(target_budget.metrics().content_bytes, 0);

    let mut occupant = Terminal::new(4, 2, target_config.clone());
    occupant
        .insert_image_content(NewImageContent {
            width: 1,
            height: 1,
            source_format: ImageSourceFormat::KittyRgba,
            alpha_mode: ImageAlphaMode::Premultiplied,
            pixels: &[9, 9, 9, 9],
            retention: ImageRetention::ExplicitDelete,
        })
        .unwrap();
    assert_eq!(target_budget.metrics().content_bytes, 4);
    assert!(matches!(
        Terminal::restore_checkpoint(&bytes, target_config),
        Err(CheckpointError::InvalidState)
    ));
    assert_eq!(target_budget.metrics().content_bytes, 4);
}

#[test]
fn restored_pending_query_reply_remains_in_parser_order() {
    let (mut original, config) = terminal();
    original.advance(b"A\x1b[6nB\x1b[5nC");
    let bytes = original.encode_checkpoint().unwrap();
    let mut restored = Terminal::restore_checkpoint(&bytes, config).unwrap();
    let events = restored.drain_events().collect::<Vec<_>>();
    assert!(events.iter().any(
        |event| matches!(event, TerminalEvent::PtyWrite(bytes) if bytes.starts_with(b"\x1b["))
    ));
    assert_eq!(events, original.drain_events().collect::<Vec<_>>());
}

#[test]
fn checkpoints_fit_full_terminals_with_deep_scrollback() {
    // A full 200x50 screen with 10,000 lines of history must stay well inside
    // the checkpoint budget, or every handoff would be refused.
    let config = TerminalConfig {
        scrollback_lines: 10_000,
        ..TerminalConfig::default()
    };
    let mut terminal = Terminal::new(200, 50, config.clone());
    let line = format!("{}\r\n", "x".repeat(200));
    for _ in 0..10_050 {
        terminal.advance(line.as_bytes());
    }
    let bytes = terminal.encode_checkpoint().unwrap();
    assert!(
        bytes.len() < MAX_TERMINAL_STATE_CHECKPOINT_BYTES * 3 / 4,
        "{} bytes",
        bytes.len()
    );
    let restored = Terminal::restore_checkpoint(&bytes, config).unwrap();
    assert_eq!(restored.encode_checkpoint().unwrap(), bytes);

    // The protocol allows 1,000,000 scrollback lines; a mostly empty history
    // of that capacity must still checkpoint.
    let config = TerminalConfig {
        scrollback_lines: 1_000_000,
        ..TerminalConfig::default()
    };
    let mut terminal = Terminal::new(80, 24, config.clone());
    terminal.advance(b"short history\r\n");
    let bytes = terminal.encode_checkpoint().unwrap();
    Terminal::restore_checkpoint(&bytes, config).unwrap();
}

#[test]
fn full_image_budget_and_deep_scrollback_checkpoint_together() {
    // Images have their own allowance, so a terminal at its default image
    // budget still checkpoints with a full-width 10,000-line history.
    let config = TerminalConfig {
        scrollback_lines: 10_000,
        ..TerminalConfig::default()
    };
    let mut terminal = Terminal::new(200, 50, config.clone());
    let line = format!("{}\r\n", "y".repeat(200));
    for _ in 0..10_050 {
        terminal.advance(line.as_bytes());
    }
    let pixels = vec![7_u8; 2048 * 2048 * 4];
    for _ in 0..2 {
        terminal
            .insert_image_content(NewImageContent {
                width: 2048,
                height: 2048,
                source_format: ImageSourceFormat::KittyRgba,
                alpha_mode: ImageAlphaMode::Premultiplied,
                pixels: &pixels,
                retention: ImageRetention::ExplicitDelete,
            })
            .unwrap();
    }
    let bytes = terminal.encode_checkpoint().unwrap();
    assert!(bytes.len() <= MAX_TERMINAL_CHECKPOINT_BYTES);
    let restored = Terminal::restore_checkpoint(&bytes, config).unwrap();
    assert_eq!(restored.encode_checkpoint().unwrap(), bytes);
}

#[test]
fn image_catalogs_past_the_checkpoint_allowance_are_too_large() {
    // Configured limits may exceed the fixed image allowance. 41 MB of pixels
    // encode past it, so capture refuses from live sizes as TooLarge.
    let mut bytes = Terminal::new(
        8,
        2,
        TerminalConfig {
            image_limits: ImageLimits {
                bytes_per_terminal: 64 * 1024 * 1024,
                ..ImageLimits::default()
            },
            ..TerminalConfig::default()
        },
    );
    let pixels = vec![7_u8; 1600 * 1600 * 4];
    for _ in 0..4 {
        bytes
            .insert_image_content(NewImageContent {
                width: 1600,
                height: 1600,
                source_format: ImageSourceFormat::KittyRgba,
                alpha_mode: ImageAlphaMode::Premultiplied,
                pixels: &pixels,
                retention: ImageRetention::ExplicitDelete,
            })
            .unwrap();
    }
    assert!(matches!(
        bytes.encode_checkpoint(),
        Err(CheckpointError::TooLarge)
    ));
}

fn osc_and_image_handoff_terminal() -> (
    Terminal,
    TerminalConfig,
    SharedImageBudget,
    SharedKittyUploadBudget,
) {
    let image_budget = SharedImageBudget::new(4 * 1024 * 1024);
    let kitty_budget = SharedKittyUploadBudget::new(2 * 1024 * 1024);
    let config = TerminalConfig {
        scrollback_lines: 64,
        shared_image_budget: Some(image_budget.clone()),
        shared_kitty_upload_budget: Some(kitty_budget.clone()),
        ..TerminalConfig::default()
    };
    let mut original = Terminal::new(20, 4, config.clone());
    original.set_cell_pixel_size(8, 16);
    original.advance(b"plain-v2-text\r\n");
    original.advance(b"\x1b]133;A\x07$ \x1b]133;B\x07ls\r\n\x1b]133;C\x07out\r\n\x1b]133;D;0\x07");
    original.advance(b"\x1b]7;file://host/tmp/work\x07");
    original.advance(b"\x1b]8;;https://example.test\x07link\x1b]8;;\x07");
    original.advance(b"\x1b]9;4;1;42\x07");
    original
        .insert_image_content(NewImageContent {
            width: 1,
            height: 1,
            source_format: ImageSourceFormat::KittyRgba,
            alpha_mode: ImageAlphaMode::Premultiplied,
            pixels: &[1, 2, 3, 4],
            retention: ImageRetention::ExplicitDelete,
        })
        .unwrap();
    (original, config, image_budget, kitty_budget)
}

#[test]
fn versioned_checkpoint_codec_upgrades_v2_handoffs() {
    assert_eq!(splinterm_terminal::CHECKPOINT_SCHEMA_MIN, 2);
    assert_eq!(splinterm_terminal::CHECKPOINT_SCHEMA_MAX, 3);
    assert_eq!(
        splinterm_terminal::TERMINAL_CHECKPOINT_SCHEMA_V2,
        splinterm_terminal::CHECKPOINT_SCHEMA_MIN
    );
    assert_eq!(
        splinterm_terminal::TERMINAL_CHECKPOINT_SCHEMA_V3,
        splinterm_terminal::CHECKPOINT_SCHEMA_MAX
    );

    let (original, config, image_budget, kitty_budget) = osc_and_image_handoff_terminal();

    assert!(matches!(
        original.encode_checkpoint_for_schema(1),
        Err(CheckpointError::UnsupportedSchema(1))
    ));
    assert!(matches!(
        original.encode_checkpoint_for_schema(4),
        Err(CheckpointError::UnsupportedSchema(4))
    ));

    let v2_bytes = original
        .encode_checkpoint_for_schema(splinterm_terminal::TERMINAL_CHECKPOINT_SCHEMA_V2)
        .unwrap();
    assert_eq!(
        Terminal::validate_checkpoint_encoding(&v2_bytes).unwrap(),
        splinterm_terminal::TERMINAL_CHECKPOINT_SCHEMA_V2
    );

    let (restored_v2, restored_v2_schema) = Terminal::restore_handoff_checkpoint_with_schema(
        &v2_bytes,
        SharedImageBudget::new(image_budget.limit()),
        SharedKittyUploadBudget::new(kitty_budget.limit()),
    )
    .unwrap();
    assert_eq!(
        restored_v2_schema,
        splinterm_terminal::TERMINAL_CHECKPOINT_SCHEMA_V2
    );
    assert_eq!(restored_v2.cwd(), None);
    assert_eq!(
        restored_v2.progress(),
        splinterm_terminal::ProgressReport::default()
    );
    assert_eq!(restored_v2.hyperlink_count(), 0);
    assert!(restored_v2.prompt_row_ids().is_empty());
    assert_eq!(restored_v2.revision(), original.revision());
    assert_eq!(restored_v2.cell_pixel_size(), Some((8, 16)));

    let upgraded_v3 = restored_v2.encode_checkpoint().unwrap();
    assert_eq!(
        Terminal::validate_checkpoint_encoding(&upgraded_v3).unwrap(),
        splinterm_terminal::TERMINAL_CHECKPOINT_SCHEMA_V3
    );

    let (restored_plain, plain_schema) =
        Terminal::restore_checkpoint_with_schema(&v2_bytes, config).unwrap();
    assert_eq!(
        plain_schema,
        splinterm_terminal::TERMINAL_CHECKPOINT_SCHEMA_V2
    );
    assert_eq!(restored_plain.revision(), original.revision());
}

#[test]
fn versioned_checkpoint_codec_round_trips_v3_handoffs() {
    let (original, _config, image_budget, kitty_budget) = osc_and_image_handoff_terminal();
    let v3_bytes = original
        .encode_checkpoint_for_schema(splinterm_terminal::TERMINAL_CHECKPOINT_SCHEMA_V3)
        .unwrap();
    assert_eq!(v3_bytes, original.encode_checkpoint().unwrap());
    let (restored_v3, restored_v3_schema) = Terminal::restore_handoff_checkpoint_with_schema(
        &v3_bytes,
        SharedImageBudget::new(image_budget.limit()),
        SharedKittyUploadBudget::new(kitty_budget.limit()),
    )
    .unwrap();
    assert_eq!(
        restored_v3_schema,
        splinterm_terminal::TERMINAL_CHECKPOINT_SCHEMA_V3
    );
    assert_eq!(restored_v3.encode_checkpoint().unwrap(), v3_bytes);
    assert_eq!(
        restored_v3.cwd().map(|cwd| cwd.path.as_str()),
        Some("/tmp/work")
    );
    assert_eq!(
        restored_v3.progress(),
        splinterm_terminal::ProgressReport {
            state: splinterm_terminal::ProgressState::Normal,
            progress: Some(42),
        }
    );
    assert!(restored_v3.hyperlink_count() > 0);
    assert_eq!(restored_v3.prompt_row_ids(), original.prompt_row_ids());
}
