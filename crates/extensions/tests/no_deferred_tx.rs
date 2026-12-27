//! Guard against reintroducing `DEFERRED` SQLite write transactions via `.transaction()`.
//!
//! All write transactions must go through `session_store::write_tx(&mut conn)`, which starts an
//! `IMMEDIATE` transaction so concurrent writers wait on `busy_timeout` instead of failing
//! immediately with `SQLITE_BUSY` when upgrading a WAL read lock.

use std::path::{Path, PathBuf};

/// Replaces Rust comments and string/char literals with whitespace (preserving newlines) so
/// source scans only inspect executable tokens.
fn strip_comments_and_strings(source: &str) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    while i < len {
        // Line comment: // ... \n
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                out.push(' ');
                i += 1;
            }
            continue;
        }

        // Block comment (supports nesting): /* ... */
        if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            out.push_str("  ");
            i += 2;
            while i < len && depth > 0 {
                if bytes[i] == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    depth += 1;
                    out.push_str("  ");
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    depth -= 1;
                    out.push_str("  ");
                    i += 2;
                } else if bytes[i] == b'\n' {
                    out.push('\n');
                    i += 1;
                } else {
                    out.push(' ');
                    i += 1;
                }
            }
            continue;
        }

        // Raw string literal: r"..." / r#"..."# / br"..." / br#"..."#
        let raw_prefix = if bytes[i] == b'r' {
            Some(i + 1)
        } else if bytes[i] == b'b' && i + 1 < len && bytes[i + 1] == b'r' {
            Some(i + 2)
        } else {
            None
        };
        if let Some(after_r) = raw_prefix {
            let prev_is_ident = i > 0 && (bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            if !prev_is_ident {
                let mut hashes = 0usize;
                let mut j = after_r;
                while j < len && bytes[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < len && bytes[j] == b'"' {
                    for _ in i..=j {
                        out.push(' ');
                    }
                    i = j + 1;
                    while i < len {
                        if bytes[i] == b'"' {
                            let mut matched = 0usize;
                            while matched < hashes && i + 1 + matched < len && bytes[i + 1 + matched] == b'#' {
                                matched += 1;
                            }
                            if matched == hashes {
                                for _ in 0..=hashes {
                                    out.push(' ');
                                }
                                i += 1 + hashes;
                                break;
                            }
                        }
                        if bytes[i] == b'\n' {
                            out.push('\n');
                        } else {
                            out.push(' ');
                        }
                        i += 1;
                    }
                    continue;
                }
            }
        }

        // Normal string literal: "..." (or b"...")
        if bytes[i] == b'"' {
            out.push(' ');
            i += 1;
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    let next = bytes[i + 1];
                    out.push(' ');
                    out.push(if next == b'\n' { '\n' } else { ' ' });
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    out.push(' ');
                    i += 1;
                    break;
                }
                out.push(if bytes[i] == b'\n' { '\n' } else { ' ' });
                i += 1;
            }
            continue;
        }

        // Char literal (skip lifetimes like `'a` / `'static` by requiring a closing `'`).
        if bytes[i] == b'\'' {
            let mut end = None;
            if i + 2 < len && bytes[i + 1] != b'\\' && bytes[i + 2] == b'\'' {
                end = Some(i + 3);
            } else if i + 3 < len && bytes[i + 1] == b'\\' {
                let mut j = i + 2;
                while j < len && j < i + 10 && bytes[j] != b'\'' && bytes[j] != b'\n' {
                    j += 1;
                }
                if j < len && bytes[j] == b'\'' {
                    end = Some(j + 1);
                }
            }
            if let Some(e) = end {
                for _ in i..e {
                    out.push(' ');
                }
                i = e;
                continue;
            }
        }

        let ch = source[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

/// Returns 1-based line numbers where executable code calls `.transaction(`.
fn find_deferred_transaction_calls(source: &str) -> Vec<usize> {
    let cleaned = strip_comments_and_strings(source);
    let bytes = cleaned.as_bytes();
    let len = bytes.len();
    let method = b"transaction";
    let mut lines = Vec::new();
    let mut line = 1usize;
    let mut i = 0usize;

    while i < len {
        if bytes[i] == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if bytes[i] == b'.' {
            let dot_line = line;
            let mut j = i + 1;
            while j < len && bytes[j].is_ascii_whitespace() {
                if bytes[j] == b'\n' {
                    line += 1;
                }
                j += 1;
            }
            if bytes[j..].starts_with(method) {
                let mut k = j + method.len();
                let next_is_ident =
                    k < len && (bytes[k].is_ascii_alphanumeric() || bytes[k] == b'_');
                if !next_is_ident {
                    while k < len && bytes[k].is_ascii_whitespace() {
                        if bytes[k] == b'\n' {
                            line += 1;
                        }
                        k += 1;
                    }
                    if k < len && bytes[k] == b'(' {
                        lines.push(dot_line);
                    }
                }
                i = k;
                continue;
            }
            i = j;
            continue;
        }
        i += 1;
    }

    lines
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().and_then(|n| n.to_str()) == Some("target") {
                continue;
            }
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn no_deferred_sqlite_transactions_in_crates() {
    let crates_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    collect_rs_files(&crates_dir, &mut files);
    files.sort();
    assert!(!files.is_empty(), "no .rs files found under {}", crates_dir.display());

    let mut offenders = Vec::new();
    for path in &files {
        let source = std::fs::read_to_string(path).unwrap();
        let rel = path.strip_prefix(&crates_dir).unwrap_or(path);
        for line in find_deferred_transaction_calls(&source) {
            offenders.push(format!("crates/{}:{line}", rel.display()));
        }
    }

    assert!(
        offenders.is_empty(),
        "Found DEFERRED rusqlite `.transaction()` call(s): {offenders:?}. \
         Use `session_store::write_tx(&mut conn)` (TransactionBehavior::Immediate) instead."
    );
}

#[test]
fn scanner_catches_deferred_calls_and_ignores_comments_and_strings() {
    let sample = r###"
        // conn.transaction() in a line comment
        /* conn.transaction() in a block /* nested */ comment */
        let s = "conn.transaction()";
        let r = r#"conn.transaction()"#;
        let ch = '.';
        let ok = write_tx(&mut conn);
        let ok2 = conn.transaction_with_behavior(TransactionBehavior::Immediate);
        let bad1 = conn.transaction();
        let bad2 = conn
            .transaction();
    "###;
    assert_eq!(find_deferred_transaction_calls(sample), vec![9, 11]);
}
