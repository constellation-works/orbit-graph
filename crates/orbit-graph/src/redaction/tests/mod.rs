use std::time::{Duration, Instant};

use super::redact;

// SQL writers in the persistence modules are deliberately enumerated.
// New INSERT/UPDATE sites change this inventory and require a decision on
// whether their values are free text or structured metadata (STD-05 §R13).
fn sql_targets(source: &str, needle: &str) -> Vec<String> {
    source
        .match_indices(needle)
        .map(|(at, _)| {
            source[at + needle.len()..]
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_')
                .collect()
        })
        .collect()
}

#[test]
fn persisted_text_writer_inventory_is_explicit() {
    let graph = include_str!("../../sync/pass1.rs");
    let history = include_str!("../../store/history.rs");
    let legacy = include_str!("../../store/legacy.rs");
    let report = include_str!("../../../../orbit-graph-changes/src/report.rs");
    // `strings` and `strings_fts` contain arbitrary extracted values;
    // their shared `value` passes through redact before either insert.
    // Symbol names and qualified names are identifiers. `signature` is free
    // text (it keeps default-argument literals) and is redacted before both
    // `symbols` and `symbols_fts` (STD-05 §R13).
    assert_eq!(
        sql_targets(graph, "INSERT INTO "),
        [
            "files",
            "symbols",
            "symbols_fts",
            "imports",
            "relations",
            "strings",
            "strings_fts",
            "configs",
            "configs_fts",
            "commands"
        ]
    );
    // Both `commands` updates store a symbol id or clear it. Command names
    // and handler ids are structured metadata, not free text (STD-05 §R13).
    assert_eq!(
        sql_targets(graph, "UPDATE "),
        ["commands", "symbols", "commands"]
    );
    assert!(graph.contains("let value = crate::redaction::redact(&string.value)"));
    assert!(
        graph.contains("crate::redaction::redact(signature)"),
        "symbol signatures must pass through the shared redactor before SQL insert (STD-05 §R13)"
    );

    // Delivery payloads, task columns and caller snapshots carry task prose.
    // Duplicate imports write only snapshots redacted before insert_delivery.
    // Symbol signatures are free text and are redacted with that payload.
    // Scope, path and cursor rows stay structured metadata.
    assert_eq!(
        sql_targets(history, "INSERT INTO "),
        [
            "history_supplied_task_snapshots",
            "history_supplied_task_snapshots",
            "history_deliveries",
            "history_tasks",
            "history_supplied_task_snapshots",
            "history_files",
            "history_path_lineage",
            "history_symbols",
            "history_scopes",
            "history_scopes"
        ]
    );
    assert_eq!(
        sql_targets(history, "UPDATE "),
        ["history_deliveries", "history_deliveries", "SET", "SET"]
    );
    // Upgrades copy scope rows, which are structured metadata. The
    // history_meta inserts move a numeric contract version to a
    // credential-free scope key and record that old SQLite pages still need
    // purging.
    assert_eq!(
        sql_targets(legacy, "INSERT INTO "),
        [
            "history_scopes",
            "history_scopes",
            "history_meta",
            "history_meta"
        ]
    );
    // The line-length backfill rewrites a stored (already redacted) payload
    // with freshly extracted files whose signatures are redacted first.
    assert_eq!(
        sql_targets(legacy, "UPDATE "),
        ["SET", "history_deliveries"]
    );
    assert!(
        legacy.contains("redact_symbol_signatures(&mut fresh)"),
        "backfilled symbol signatures must be redacted before the payload write (STD-05 §R13)"
    );
    assert!(history.contains("let change = &redacted;"));
    assert!(history.contains("redact_task(&mut snapshot)"));
    assert!(
        history.contains("redact_symbol_signatures(&mut redacted)"),
        "history symbol signatures must be redacted before payload and column writes (STD-05 §R13)"
    );
    let recommend = include_str!("../../recommend.rs");
    assert!(
        recommend.contains("redact_cached_signatures(&mut symbols)"),
        "target-symbol cache signatures must be redacted before the cache is written (STD-05 §R13)"
    );

    // One declaration plus two excerpt constructors, both redacted.
    assert_eq!(report.matches("SourceExcerpt {").count(), 3);
    assert_eq!(report.matches("orbit_graph::redaction::redact(").count(), 2);
}

#[test]
fn masks_credentials_and_preserves_identifiers() {
    assert_eq!(
        redact("sk-learn-utils task-ORB-1 risk-assessment"),
        "sk-learn-utils task-ORB-1 risk-assessment"
    );
    assert_eq!(
        redact("GITHUB_TOKEN=ghp_12345678901234567890"),
        "GITHUB_TOKEN=[REDACTED_SECRET]"
    );
    assert_eq!(
        redact("https://deploy:password@gitlab.example/repo"),
        "https://deploy:[REDACTED_SECRET]@gitlab.example/repo"
    );
    assert_eq!(
        redact("Authorization: Bearer abc.def.ghi"),
        "Authorization: Bearer [REDACTED_SECRET]"
    );
    assert_eq!(
        redact("xghp_12345678901234567890"),
        "xghp_12345678901234567890"
    );
    assert_eq!(
        redact("-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----"),
        "[REDACTED_SECRET]"
    );
    for secret in [
        "gho_12345678901234567890",
        "github_pat_12345678901234567890",
        "glpat-12345678901234567890",
        "sk-123456789012345678901234",
        "sk-proj-123456789012345678901234",
        "xoxb-12345678901234567890",
        "xoxp-12345678901234567890",
        "AKIAABCDEFGHIJKLMNOP",
    ] {
        assert_eq!(redact(secret), "[REDACTED_SECRET]", "{secret}");
    }
}

#[test]
fn footerless_pem_headers_redact_within_bound() {
    // About 4 MB of headers and no footer. Searching the rest of the input for
    // each header made this quadratic (STD-05 §R13).
    let input = "-----BEGIN A PRIVATE KEY-----".repeat(140_000);
    let started = Instant::now();
    let output = redact(&input);
    let elapsed = started.elapsed();
    assert_eq!(output, input);
    assert!(
        elapsed < Duration::from_secs(1),
        "redaction took {elapsed:?}"
    );
}

#[test]
fn footerless_pem_headers_with_distinct_labels_redact_within_bound() {
    // Distinct labels have distinct footers, so memoizing one search per
    // footer would still scan the input once per header.
    let input: String = (0..100_000)
        .map(|n| format!("-----BEGIN K{n} PRIVATE KEY-----"))
        .collect();
    let started = Instant::now();
    let output = redact(&input);
    let elapsed = started.elapsed();
    assert_eq!(output, input);
    assert!(
        elapsed < Duration::from_secs(1),
        "redaction took {elapsed:?}"
    );
}

#[test]
fn pem_block_footer_must_match_label_and_follow_header() {
    // A footer for another label does not close the block.
    assert_eq!(
        redact("-----BEGIN A PRIVATE KEY-----\nabc\n-----END B PRIVATE KEY-----"),
        "-----BEGIN A PRIVATE KEY-----\nabc\n-----END B PRIVATE KEY-----"
    );
    // A footer before the header does not close it.
    assert_eq!(
        redact("-----END A PRIVATE KEY-----\n-----BEGIN A PRIVATE KEY-----\nabc"),
        "-----END A PRIVATE KEY-----\n-----BEGIN A PRIVATE KEY-----\nabc"
    );
    // A footer-less header does not hide a complete block after it.
    assert_eq!(
        redact(
            "-----BEGIN B PRIVATE KEY-----\n-----BEGIN A PRIVATE KEY-----\nabc\n-----END A PRIVATE KEY-----"
        ),
        "-----BEGIN B PRIVATE KEY-----\n[REDACTED_SECRET]"
    );
    // A footer-less header's label is still scanned for credential shapes.
    assert_eq!(
        redact("-----BEGIN sk-123456789012345678901234 PRIVATE KEY-----"),
        "-----BEGIN [REDACTED_SECRET] PRIVATE KEY-----"
    );
}
