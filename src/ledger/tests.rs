use super::*;

fn dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("orbix-ledger-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir
}

fn manual(pane: &str, cost: &str, note: Option<&str>) -> Draft {
    Draft {
        source: Source::Manual,
        pane_id: Some(pane.into()),
        agent: None,
        kind: Some("codex".into()),
        model: Some("gpt-5.1".into()),
        task: Some("backend".into()),
        cost: Usd::parse(cost).unwrap(),
        tokens_in: 120,
        tokens_out: 30,
        session: None,
        session_cost: None,
        note: note.map(str::to_owned),
    }
}

#[test]
fn usd_round_trips_as_an_exact_decimal_string() {
    for (text, micros, decimal) in [
        ("0.42", 420_000, "0.42"),
        ("12", 12_000_000, "12"),
        ("1.5", 1_500_000, "1.5"),
        ("0.000001", 1, "0.000001"),
        ("-0.5", -500_000, "-0.5"),
        ("+3.10", 3_100_000, "3.1"),
        (" 2 ", 2_000_000, "2"),
    ] {
        let usd = Usd::parse(text).unwrap();
        assert_eq!(usd.micros(), micros, "{text}");
        assert_eq!(usd.to_decimal(), decimal, "{text}");
        assert_eq!(
            serde_json::to_value(usd).unwrap(),
            serde_json::json!(decimal)
        );
        assert_eq!(
            serde_json::from_value::<Usd>(serde_json::json!(decimal)).unwrap(),
            usd
        );
        // A JSON number is accepted too.
        assert_eq!(
            serde_json::from_value::<Usd>(serde_json::json!(0.42))
                .unwrap()
                .micros(),
            420_000
        );
    }
    assert_eq!(Usd::parse("0.42").unwrap().as_f64(), 0.42);
    assert!(!Usd::parse("0.42").unwrap().is_zero());
    for bad in [
        "",
        "abc",
        "1.1234567",
        "--1",
        "1e3",
        "0x10",
        "99999999999999999999",
    ] {
        assert!(Usd::parse(bad).is_err(), "{bad:?}");
    }
    assert!(Usd::parse("1.").is_ok());
    assert_eq!(
        Usd::from_micros(1_000_000)
            .saturating_sub(Usd::from_micros(2_000_000))
            .micros(),
        -1_000_000
    );
    assert_eq!(Usd::ZERO.to_decimal(), "0");
}

#[test]
fn entries_form_a_hash_chain_that_verifies_and_tampering_is_detected() {
    let dir = dir("chain");
    let path = dir.join("ledger.jsonl");
    let ledger = Ledger::open(path.clone());
    let first = ledger.append(manual("w1:p1", "0.42", None)).unwrap();
    let second = ledger
        .append(manual(
            "w1:p2",
            "0.58",
            Some("token=sk-abcdefghijklmnopqrstuvwx"),
        ))
        .unwrap();
    assert_eq!(first.body.id, "c1");
    assert_eq!(second.body.id, "c2");
    assert_eq!(first.body.prev_hash, GENESIS_HASH);
    assert_eq!(second.body.prev_hash, first.hash);
    assert_eq!(first.hash, first.body.compute_hash());
    assert_eq!(
        second.body.note.as_deref(),
        Some(crate::redact::REDACTED),
        "a note that names a secret is hidden whole"
    );
    assert_eq!(first.body.source, Source::Manual);
    assert_eq!(first.body.tokens_in, Some(120));
    assert_eq!(
        serde_json::to_value(first.body.cost_usd).unwrap(),
        serde_json::json!("0.42")
    );

    let verified = verify(&path).unwrap();
    assert_eq!((verified.count, verified.broken.clone()), (2, None));
    assert_eq!(verified.first_ts, Some(first.body.ts));

    // An edited cost breaks the hash at its entry.
    let text = std::fs::read_to_string(&path).unwrap();
    let edited = text.replace("\"cost_usd\":\"0.42\"", "\"cost_usd\":\"0.00\"");
    assert_ne!(edited, text);
    std::fs::write(&path, &edited).unwrap();
    let verified = verify(&path).unwrap();
    let broken = verified.broken.unwrap();
    assert_eq!(broken.seq, 1);
    assert!(
        broken
            .reason
            .contains("does not match the record's content"),
        "{}",
        broken.reason
    );
    assert!(broken_message(&path, &broken).contains("ledger chain broken at entry 1"));

    // Deleting the first entry breaks the sequence; the file is restored after.
    let mut lines: Vec<&str> = text.lines().collect();
    lines.remove(0);
    std::fs::write(&path, lines.join("\n") + "\n").unwrap();
    let verified = verify(&path).unwrap();
    assert_eq!(verified.broken.unwrap().seq, 1);
    std::fs::write(&path, &text).unwrap();
    assert_eq!(verify(&path).unwrap().broken, None);

    let entries = read(&path).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].body.tokens_out, Some(30));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_second_writer_continues_the_same_chain_and_the_disabled_ledger_records_nothing() {
    let dir = dir("two-writers");
    let path = dir.join("ledger.jsonl");
    let server = Ledger::open(path.clone());
    let night = Ledger::open(path.clone());
    server.append(manual("w1:p1", "1", None)).unwrap();
    night.append(manual("w1:p2", "2", None)).unwrap();
    server.append(manual("w1:p1", "3", None)).unwrap();
    let verified = verify(&path).unwrap();
    assert_eq!((verified.count, verified.broken.clone()), (3, None));
    let entries = read(&path).unwrap();
    assert_eq!(entries[2].body.prev_hash, entries[1].hash);

    let disabled = Ledger::disabled();
    assert!(disabled.path().is_none());
    assert!(disabled.append(manual("w1:p1", "1", None)).is_none());
    assert!(!path.with_file_name("elsewhere.jsonl").exists());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn notes_are_capped_and_schema_names_the_decimal_string() {
    let long: String = "n".repeat(NOTE_CHARS * 2);
    let draft = Draft {
        note: Some(long),
        ..manual("w1:p1", "1", None)
    };
    let dir = dir("note");
    let ledger = Ledger::open(dir.join("ledger.jsonl"));
    let entry = ledger.append(draft).unwrap();
    assert_eq!(
        entry.body.note.as_ref().unwrap().chars().count(),
        NOTE_CHARS
    );
    let schema = serde_json::to_value(schemars::schema_for!(Usd)).unwrap();
    assert_eq!(schema["type"], "string");
    assert!(schema["description"]
        .as_str()
        .unwrap()
        .contains("decimal string"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn identifiers_are_capped_and_stripped_whatever_path_they_come_in_on() {
    let dir = dir("identifiers");
    let ledger = Ledger::open(dir.join("ledger.jsonl"));
    let long: String = "x".repeat(IDENTIFIER_CHARS * 2);
    let dirty = format!("gpt\x1b[31m\n{long}\x1b[0m\r");
    // A hook payload: the model and session come straight from the hook.
    let report = Report {
        agent: "claude".into(),
        model: Some(dirty.clone()),
        session: Some("s\x1b[2J 1\n".into()),
        increment: Some(CostSoFar {
            cost: Usd::parse("0.01").unwrap(),
            tokens_in: 1,
            tokens_out: 1,
        }),
        session_total: None,
    };
    let draft = ledger
        .report_draft(
            Source::Hook,
            "w1:p7",
            &report,
            Some("backend\thelp".into()),
            None,
        )
        .unwrap();
    let hook = ledger.append(draft).unwrap();
    // A manual entry: the model, kind, and task are the caller's words.
    let draft = Draft {
        model: Some(dirty),
        kind: Some("codex\n".into()),
        task: Some(format!("{long}\n")),
        pane_id: Some("w1:p7\n".into()),
        ..manual("w1:p7", "0.01", None)
    };
    let manual = ledger.append(draft).unwrap();
    let capped = format!("{}…", &long[..IDENTIFIER_CHARS]);
    for (entry, task) in [(&hook, "backend help".to_owned()), (&manual, capped)] {
        let model = entry.body.model.as_deref().unwrap();
        assert!(model.starts_with("gpt x"), "{model}");
        assert!(model.ends_with('…'), "{model}");
        assert_eq!(model.chars().count(), IDENTIFIER_CHARS + 1);
        assert_eq!(entry.body.task.as_deref(), Some(task.as_str()));
        assert_eq!(entry.body.pane_id.as_deref(), Some("w1:p7"));
        for text in [
            model,
            entry.body.task.as_deref().unwrap(),
            entry.body.kind.as_deref().unwrap(),
        ] {
            assert!(!text.chars().any(char::is_control), "{text:?}");
        }
    }
    assert_eq!(hook.body.session.as_deref(), Some("s 1"));
    assert_eq!(manual.body.kind.as_deref(), Some("codex"));
    // The chain still verifies over what was written.
    assert!(verify(&dir.join(LEDGER_FILE_NAME))
        .unwrap()
        .broken
        .is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_driver_cost_report_is_recorded_through_security() {
    let dir = dir("driver");
    let security = crate::security::Security::open(dir.clone());
    // What the driver reported is the session's running total: the ledger keeps
    // the delta over the previous report of the same session.
    let total = |usd: &str, tokens: u64| Report {
        agent: "codex".into(),
        model: Some("gpt-5.1".into()),
        session: Some("s-7".into()),
        increment: None,
        session_total: Some(CostSoFar {
            cost: Usd::parse(usd).unwrap(),
            tokens_in: tokens,
            tokens_out: tokens / 4,
        }),
    };
    let recorded = security
        .record_driver_cost("w1:p2", &total("0.07", 1_200), Some("r7".into()))
        .unwrap();
    assert!(recorded.breaches.is_empty());
    assert_eq!(recorded.entry.body.source, Source::Driver);
    assert_eq!(recorded.entry.body.kind.as_deref(), Some("codex"));
    assert_eq!(recorded.entry.body.tokens_in, Some(1_200));
    let recorded = security
        .record_driver_cost("w1:p2", &total("0.10", 1_700), Some("r7".into()))
        .unwrap();
    assert_eq!(
        recorded.entry.body.cost_usd.to_decimal(),
        "0.03",
        "the delta"
    );
    assert_eq!(recorded.entry.body.tokens_in, Some(500));
    let entries = read(&dir.join(LEDGER_FILE_NAME)).unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries
        .iter()
        .all(|entry| entry.body.task.as_deref() == Some("r7")));
    assert!(verify(&dir.join(LEDGER_FILE_NAME))
        .unwrap()
        .broken
        .is_none());
    std::fs::remove_dir_all(&dir).unwrap();
}
