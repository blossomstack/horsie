//! One place that turns a path as it was written (a tool argument, or a word in a Git Bash
//! command) into the form the path policy compares (#HorsieDev/214).
//!
//! On Unix every function here is the identity (or the exact check the policy used before), so
//! Unix decisions don't change. On Windows:
//! - `C:\x`, `C:/x`, mixed separators, `\\?\C:\x`, `\\.\C:\x`, `\??\C:\x` all become `C:\x`;
//! - Git Bash spellings `/c/x`, `/cygdrive/c/x`, `/proc/cygdrive/c/x` become `C:\x` in shell words;
//!   `/tmp` maps to the user temp dir and other `/`-rooted words to the Git for Windows root;
//! - NTFS aliases are folded: a `:stream` suffix and trailing dots/spaces are dropped from each
//!   component, and comparisons are case-insensitive (canonical paths are lower-cased);
//! - anything that can't be pinned to one local path (UNC shares, which may alias a local drive
//!   through `\\localhost\C$`; the device namespace; MSYS `/proc` and `/dev` entries; `/`-rooted
//!   tool paths, which Git Bash and Win32 resolve differently) becomes an *unresolvable* marker
//!   path. The policy treats it as possibly reaching every protected root and never as inside an
//!   allowed one, so it fails closed.
//!
//! The string transforms are pure and take their environment as arguments, so they are unit
//! tested on every OS.

use std::path::{Path, PathBuf};

/// Prefix of the marker path for a path that can't be resolved statically (Windows only).
/// `\\?\` + a name that is not a drive, `UNC` or volume: it never touches the network and no
/// real root starts with it.
pub const UNRESOLVABLE_PREFIX: &str = r"\\?\horsie-unresolvable\";

/// How a raw path is going to be interpreted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathSyntax {
    /// A word in a Git Bash command: MSYS mounts apply (`/c/x`, `/tmp`, `/usr/bin`).
    ShellWord,
    /// A tool argument (`file_path` of Write/Read, native `path`): Win32 semantics. `/`-rooted
    /// paths are ambiguous here (Git Bash or Win32?) and so unresolvable.
    Literal,
}

/// The parts of the Git Bash environment that decide where `/`-rooted words point.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MsysMounts {
    /// Git for Windows install root (`/`), e.g. `C:\Program Files\Git`.
    pub root: Option<String>,
    /// `/tmp` (Git for Windows mounts the user temp dir there).
    pub tmp: Option<String>,
}

/// Result of turning a raw Windows path string into a native one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WinPath {
    /// `X:\...` absolute path, or a relative path with `\` separators.
    Path(String),
    /// `X:rest`: relative to drive X's current directory.
    DriveRelative { drive: char, rest: String },
    /// `\rest` in a shell word: a Win32 path on the current directory's drive.
    CwdDriveRooted(String),
    /// Can't be pinned to one local path; the reason is kept for messages.
    Unresolvable(String),
}

fn is_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn split_first(s: &str) -> (&str, &str) {
    match s.find('\\') {
        Some(i) => (&s[..i], &s[i + 1..]),
        None => (s, ""),
    }
}

fn join_root(root: &str, rest: &str) -> String {
    let root = root.trim_end_matches(['\\', '/']);
    if rest.is_empty() {
        format!("{root}\\")
    } else {
        format!("{root}\\{rest}")
    }
}

fn drive_path(letter: &str, rest: &str) -> String {
    format!("{}:\\{rest}", letter.to_ascii_uppercase())
}

/// `true` if `s` has a character that Win32's best-fit ANSI conversion can turn into a path
/// metacharacter (`\ / : . "` and friends), so the path the OS opens may differ from the one we
/// see: the whole full-width block U+FF01–FF5E (`：＼／．＂`…), plus one-dot leader, fraction
/// slash, small full stop/colon/reverse solidus, ratio, set minus, division slash, modifier
/// colons, typographic and ditto quotes, double prime, yen and won signs (#HorsieDev/214 F7/N4).
pub fn has_best_fit_lookalike(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(c, '\u{FF01}'..='\u{FF5E}')
            || matches!(
                c,
                '\u{2024}' // one dot leader -> .
                    | '\u{2025}' // two dot leader
                    | '\u{2026}' // ellipsis
                    | '\u{FE52}' // small full stop -> .
                    | '\u{2044}' // fraction slash -> /
                    | '\u{2215}' // division slash -> /
                    | '\u{29F8}' // big solidus -> /
                    | '\u{2216}' // set minus -> \
                    | '\u{29F5}' // reverse solidus operator -> \
                    | '\u{29F9}' // big reverse solidus -> \
                    | '\u{FE68}' // small reverse solidus -> \
                    | '\u{FE55}' // small colon -> :
                    | '\u{2236}' // ratio -> :
                    | '\u{A789}' // modifier letter colon -> :
                    | '\u{02F8}' // modifier letter raised colon -> :
                    | '\u{0589}' // Armenian full stop -> :
                    | '\u{201C}' | '\u{201D}' | '\u{201E}' | '\u{201F}' // quotes -> "
                    | '\u{2033}' | '\u{02BA}' | '\u{02DD}' | '\u{02EE}' | '\u{3003}' // -> "
                    | '\u{00A5}' // yen -> \ (Japanese code pages)
                    | '\u{20A9}' // won -> \ (Korean code pages)
            )
    })
}

/// Windows semantics for `raw`, on any host. See the module docs.
pub fn windows_text_to_native(raw: &str, syntax: PathSyntax, mounts: &MsysMounts) -> WinPath {
    if has_best_fit_lookalike(raw) {
        return WinPath::Unresolvable(raw.to_string());
    }
    let s = raw.replace('/', "\\");
    // Verbatim / device / NT-object prefixes.
    for prefix in [r"\\?\", r"\\.\", r"\??\"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            if is_drive_prefix(rest) && (rest.len() == 2 || rest.as_bytes()[2] == b'\\') {
                // Win32 doesn't strip trailing dots and spaces from verbatim paths, so `j.` is
                // a different name from `j` there (e.g. a junction) and can't be folded.
                let unfoldable = rest.split('\\').skip(1).any(|seg| {
                    seg != "." && seg != ".." && seg.ends_with(['.', ' '])
                });
                if unfoldable {
                    return WinPath::Unresolvable(raw.to_string());
                }
                return windows_text_to_native(rest, syntax, mounts);
            }
            return WinPath::Unresolvable(raw.to_string());
        }
    }
    if s.starts_with(r"\\") {
        // UNC (`\\server\share`, Git Bash `//server/share`): may alias a local drive.
        return WinPath::Unresolvable(raw.to_string());
    }
    if is_drive_prefix(&s) {
        let drive = s.as_bytes()[0] as char;
        let rest = &s[2..];
        return match rest.strip_prefix('\\') {
            Some(abs) => WinPath::Path(format!("{}:\\{abs}", drive.to_ascii_uppercase())),
            None => WinPath::DriveRelative {
                drive: drive.to_ascii_uppercase(),
                rest: rest.to_string(),
            },
        };
    }
    let Some(posix) = s.strip_prefix('\\') else {
        return WinPath::Path(s);
    };
    if syntax == PathSyntax::Literal {
        return WinPath::Unresolvable(raw.to_string());
    }
    // Cygwin/Git Bash treat a path that starts with a backslash as a Win32 path, rooted at
    // the current directory's drive; only `/`-rooted words go through the mount table.
    if raw.starts_with('\\') {
        return WinPath::CwdDriveRooted(posix.to_string());
    }
    let (first, rest) = split_first(posix);
    let lower = first.to_ascii_lowercase();
    if first.len() == 1 && first.as_bytes()[0].is_ascii_alphabetic() {
        return WinPath::Path(drive_path(first, rest));
    }
    match lower.as_str() {
        "cygdrive" => {
            let (letter, tail) = split_first(rest);
            if letter.len() == 1 && letter.as_bytes()[0].is_ascii_alphabetic() {
                WinPath::Path(drive_path(letter, tail))
            } else {
                WinPath::Unresolvable(raw.to_string())
            }
        }
        // WSL's `/mnt/c` (reachable through `wsl` or System32's `bash.exe`): Git Bash would
        // read it as `<root>\mnt\c`, WSL as `C:\`. Don't guess.
        "mnt" => WinPath::Unresolvable(raw.to_string()),
        "proc" => {
            let (second, tail) = split_first(rest);
            let (letter, tail) = split_first(tail);
            if second.eq_ignore_ascii_case("cygdrive")
                && letter.len() == 1
                && letter.as_bytes()[0].is_ascii_alphabetic()
            {
                WinPath::Path(drive_path(letter, tail))
            } else {
                WinPath::Unresolvable(raw.to_string())
            }
        }
        "dev" => {
            let (second, _) = split_first(rest);
            let harmless = matches!(
                second.to_ascii_lowercase().as_str(),
                "null" | "zero" | "random" | "urandom" | "stdin" | "stdout" | "stderr" | "tty" | "fd"
            );
            // `/dev/null`, `/dev/stdout`, ...: Windows' `NUL` device (a reserved name in every
            // directory), so they stay harmless relative paths.
            if harmless {
                WinPath::Path("NUL".to_string())
            } else {
                WinPath::Unresolvable(raw.to_string())
            }
        }
        "tmp" => match &mounts.tmp {
            Some(tmp) => WinPath::Path(join_root(tmp, rest)),
            None => WinPath::Unresolvable(raw.to_string()),
        },
        _ => match &mounts.root {
            // Git for Windows mounts `/bin` and `/lib` from `/usr`.
            Some(root) if lower == "bin" || lower == "lib" => {
                WinPath::Path(join_root(root, &format!("usr\\{posix}")))
            }
            Some(root) => WinPath::Path(join_root(root, posix)),
            None => WinPath::Unresolvable(raw.to_string()),
        },
    }
}

/// Folds the NTFS aliases out of one path component: drops a `:stream` suffix and trailing
/// dots and spaces. Returns `None` when nothing would be left (e.g. `...`), which can't be
/// pinned down statically.
pub fn fold_windows_component(seg: &str) -> Option<String> {
    if seg == "." || seg == ".." {
        return Some(seg.to_string());
    }
    // A glob/brace pattern is folded only after bash expands it, so it can't be folded here:
    // `[s:]paces` must stay a pattern that matches `spaces`. If folding would change it, the
    // expansion can't be predicted.
    if is_glob_like_component(seg) {
        return (!seg.contains(':') && !seg.ends_with(['.', ' '])).then(|| seg.to_string());
    }
    let base = seg.split(':').next().unwrap_or(seg);
    let trimmed = base.trim_end_matches(['.', ' ']);
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// `true` if bash could expand `seg` as a pattern: `*`, `?`, a `[...]` class, an extglob or
/// zsh group `(..)`, or a brace group `{..}`. A lone `{` or `[` (awk code like `{print $1 `) is
/// literal text, not a pattern.
fn is_glob_like_component(seg: &str) -> bool {
    let closes = |open: char, close: char| {
        seg.find(open)
            .is_some_and(|i| seg[i + open.len_utf8()..].contains(close))
    };
    seg.contains(['*', '?']) || closes('[', ']') || closes('{', '}') || closes('(', ')')
}

/// The case-insensitive comparison key for a canonical Windows path string: lower-cased (NTFS
/// compares names case-insensitively; this misses only the rare per-directory case-sensitive
/// folders).
pub fn windows_case_key(s: &str) -> String {
    // NTFS compares names by upper-casing each UTF-16 unit with its $UpCase table (simple
    // 1:1 mappings), so `bın` (dotless ı) and `ſettings` (long s) name `BIN`/`SETTINGS`.
    // Fold the same way, then lower-case for display: simple upper, then simple lower.
    s.chars()
        .map(|c| {
            let mut up = c.to_uppercase();
            let u = match (up.next(), up.next()) {
                (Some(u), None) => u,
                _ => c,
            };
            let mut low = u.to_lowercase();
            match (low.next(), low.next()) {
                (Some(l), None) => l,
                _ => u,
            }
        })
        .collect()
}

/// `true` on Windows when `path` is the unresolvable marker. Always `false` elsewhere.
pub fn is_unresolvable(path: &Path) -> bool {
    cfg!(windows) && path.to_string_lossy().starts_with(UNRESOLVABLE_PREFIX)
}

/// The marker path for a raw path that can't be resolved.
pub fn unresolvable_marker(raw: &str) -> PathBuf {
    let tail: String = raw
        .chars()
        .map(|c| if matches!(c, '\\' | '/' | ':') { '_' } else { c })
        .collect();
    PathBuf::from(format!("{UNRESOLVABLE_PREFIX}{tail}"))
}

/// The MSYS mounts of the Git Bash this process uses (`None` root without Git Bash).
pub fn current_msys_mounts() -> MsysMounts {
    MsysMounts {
        root: crate::git_bash::git_bash().map(|g| g.root.to_string_lossy().into_owned()),
        tmp: Some(std::env::temp_dir().to_string_lossy().into_owned()),
    }
}

/// Turns `raw` into a native path for this OS, joined onto `working_dir` when relative. On
/// Unix this is just `working_dir.join(raw)` (or `raw` when absolute).
pub fn to_native(working_dir: &Path, raw: &str, syntax: PathSyntax) -> PathBuf {
    if !cfg!(windows) {
        let p = PathBuf::from(raw);
        return if p.is_absolute() { p } else { working_dir.join(p) };
    }
    match windows_text_to_native(raw, syntax, &current_msys_mounts()) {
        WinPath::Path(p) => {
            if is_drive_prefix(&p) {
                PathBuf::from(p)
            } else {
                working_dir.join(p)
            }
        }
        // `s:a:b:` (a sed script), `a:b`: on a drive that doesn't exist it can't reach any
        // file, so it is just a path nobody protects.
        WinPath::DriveRelative { drive, rest } if !Path::new(&format!("{drive}:\\")).exists() => {
            PathBuf::from(format!("{drive}:\\{rest}"))
        }
        // A tool's `C:foo` is resolved by the process doing the I/O against ITS current
        // directory on drive C (Horsie's own for native tools), not the session's.
        WinPath::DriveRelative { drive, rest } if syntax == PathSyntax::Literal => {
            unresolvable_marker(&format!("{drive}:{rest}"))
        }
        // A shell word's `C:name` (no separator after the colon). Probed on the Windows CI
        // runner (#HorsieDev/214 F2): Git Bash creates a file literally named `C:name` in the
        // shell's cwd, from a C: or a D: cwd alike; a native program would read it as
        // drive-relative, which is the same cwd only when the cwd is on that drive. So a
        // same-drive `C:name` is `<cwd>\name`; anything else (another drive, or separators in
        // `rest`, which make Cygwin treat it as a Win32 path) is unproven and unresolvable.
        WinPath::DriveRelative { drive, rest } => {
            let wd = working_dir.to_string_lossy();
            let same_drive = is_drive_prefix(&wd)
                && wd.as_bytes()[0].eq_ignore_ascii_case(&(drive as u8));
            if same_drive && !rest.is_empty() && !rest.contains(['\\', '/']) && rest != ".." {
                working_dir.join(rest)
            } else {
                unresolvable_marker(&format!("{drive}:{rest}"))
            }
        }
        WinPath::CwdDriveRooted(rest) => {
            let wd = working_dir.to_string_lossy();
            if is_drive_prefix(&wd) {
                PathBuf::from(format!("{}:\\{rest}", wd.as_bytes()[0].to_ascii_uppercase() as char))
            } else {
                unresolvable_marker(&format!("\\{rest}"))
            }
        }
        WinPath::Unresolvable(raw) => unresolvable_marker(&raw),
    }
}

/// Converts an already-native path from Rust (store dirs, working dirs, `canonicalize` output)
/// into the comparable form: verbatim prefixes stripped, UNC marked unresolvable. Identity on
/// Unix.
pub fn native_from_os(path: &Path) -> PathBuf {
    if !cfg!(windows) || is_unresolvable(path) {
        return path.to_path_buf();
    }
    let s = path.to_string_lossy();
    match native_os_text(&s) {
        Some(p) => PathBuf::from(p),
        None => unresolvable_marker(&s),
    }
}

/// Win32 semantics for a path Rust produced: verbatim/device prefixes of a drive path are
/// stripped; UNC and other namespaces are `None` (unresolvable); anything else, including a
/// drive-less rooted `\x`, is kept as is.
pub fn native_os_text(s: &str) -> Option<String> {
    let t = s.replace('/', "\\");
    for prefix in [r"\\?\", r"\\.\", r"\??\"] {
        if let Some(rest) = t.strip_prefix(prefix) {
            return (is_drive_prefix(rest) && (rest.len() == 2 || rest.as_bytes()[2] == b'\\'))
                .then(|| rest.to_string());
        }
    }
    (!t.starts_with(r"\\")).then_some(t)
}

/// The comparison form of an already-resolved path (no filesystem access): [`native_from_os`],
/// NTFS aliases folded out of each component, lower-cased. Idempotent; identity on Unix.
pub fn comparable(path: &Path) -> PathBuf {
    if !cfg!(windows) {
        return path.to_path_buf();
    }
    let native = native_from_os(path);
    if is_unresolvable(&native) {
        return native;
    }
    let mut folded = PathBuf::new();
    for comp in native.components() {
        match comp {
            std::path::Component::Normal(seg) => match fold_windows_component(&seg.to_string_lossy()) {
                Some(f) => folded.push(f),
                None => return unresolvable_marker(&path.to_string_lossy()),
            },
            other => folded.push(other.as_os_str()),
        }
    }
    PathBuf::from(windows_case_key(&folded.to_string_lossy()))
}

/// Windows: the words of shell text `raw` with quotes removed but every backslash kept, i.e.
/// read the way a native `C:\x` path pasted unquoted looks rather than the way bash parses it.
/// The gate checks these as extra path candidates (#HorsieDev/214).
pub fn backslash_kept_words(raw: &str) -> Vec<String> {
    shell_words(raw, true)
}

/// Splits shell text into words with bash quoting rules: single quotes are literal, double
/// quotes only unescape `\"`, `\\`, `\$` and `` \` ``, and words end at whitespace and
/// `; | & < > ( ) ` =`. An unquoted `\x` becomes `x` (bash), or stays `\x` with
/// `keep_unquoted_backslashes` (how a pasted native `C:\x` path looks). The one splitter for both
/// readings the Windows gate checks (#HorsieDev/214).
pub fn shell_words(raw: &str, keep_unquoted_backslashes: bool) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let all: Vec<char> = raw.chars().collect();
    let mut idx = 0;
    // `$'...'` (ANSI-C quoting) decodes to its text; `$"..."` is a double-quoted string. Both
    // only outside quotes: inside `"..."` or `'...'`, `$'` is literal text (N3).
    let mut cleaned = String::with_capacity(raw.len());
    let mut quote: Option<char> = None;
    // One entry per open `(`: `Some(outer quote)` for a `$(` command substitution (it starts a
    // fresh quoting context, even inside `"..."`, and its `)` restores the outer one), `None` for
    // a plain `(` subshell/group, whose `)` must not end the substitution (L2).
    let mut subst_stack: Vec<Option<Option<char>>> = Vec::new();
    while idx < all.len() {
        let c = all[idx];
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                }
                cleaned.push(c);
                idx += 1;
                continue;
            }
            Some(_) => {
                // Inside double quotes: `\x` escapes are kept as is; only `"` ends it.
                if c == '\\' && idx + 1 < all.len() {
                    cleaned.push(c);
                    cleaned.push(all[idx + 1]);
                    idx += 2;
                    continue;
                }
                if c == '$' && all.get(idx + 1) == Some(&'(') {
                    subst_stack.push(Some(quote));
                    quote = None;
                    cleaned.push_str("$(");
                    idx += 2;
                    continue;
                }
                if c == '"' {
                    quote = None;
                }
                cleaned.push(c);
                idx += 1;
                continue;
            }
            None => {}
        }
        if c == '$' && all.get(idx + 1) == Some(&'(') {
            subst_stack.push(Some(None));
            cleaned.push_str("$(");
            idx += 2;
            continue;
        }
        if c == '(' {
            subst_stack.push(None);
            cleaned.push(c);
            idx += 1;
            continue;
        }
        if c == ')' {
            if let Some(Some(outer)) = subst_stack.pop() {
                quote = outer;
            }
            cleaned.push(c);
            idx += 1;
            continue;
        }
        if c == '\\' && idx + 1 < all.len() {
            cleaned.push(c);
            cleaned.push(all[idx + 1]);
            idx += 2;
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            cleaned.push(c);
            idx += 1;
            continue;
        }
        if all[idx] == '$' && all.get(idx + 1) == Some(&'\'') {
            if let Some((text, next)) = ansi_c_quoted(&all, idx + 1) {
                // Re-quote as a plain single-quoted string (`'` inside becomes `'\''`).
                cleaned.push('\'');
                cleaned.push_str(&text.replace('\'', "'\\''"));
                cleaned.push('\'');
                idx = next;
                continue;
            }
        }
        if all[idx] == '$' && all.get(idx + 1) == Some(&'"') {
            idx += 1;
            continue;
        }
        cleaned.push(all[idx]);
        idx += 1;
    }
    let mut chars = cleaned.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                for n in chars.by_ref() {
                    if n == '\'' {
                        break;
                    }
                    cur.push(n);
                }
            }
            '"' => {
                while let Some(n) = chars.next() {
                    match n {
                        '"' => break,
                        '\\' if matches!(chars.peek(), Some('"' | '\\' | '$' | '`')) => {
                            cur.push(chars.next().unwrap_or('\\'));
                        }
                        other => cur.push(other),
                    }
                }
            }
            '\\' => {
                if keep_unquoted_backslashes {
                    cur.push('\\');
                }
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            c if c.is_whitespace()
                || matches!(c, ';' | '|' | '&' | '<' | '>' | '(' | ')' | '`' | '=') =>
            {
                if !cur.is_empty() {
                    words.push(std::mem::take(&mut cur));
                }
            }
            other => cur.push(other),
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

/// Windows: one more reading of an absolute `X:\...` word whose backslashes may each be a path
/// separator (a native path) or a bash escape (`b\in` = `bin`): a backslash counts as a
/// separator when the path before it is an existing directory, as an escape otherwise. `None`
/// for other words or when the reading is the word itself.
pub fn fs_guided_backslash_reading(word: &str) -> Option<String> {
    if !is_drive_prefix(word) || !word.contains('\\') {
        return None;
    }
    let mut parts = word.split('\\');
    let mut cur = parts.next()?.to_string();
    for part in parts {
        let dir = if cur.ends_with(':') { format!("{cur}\\") } else { cur.clone() };
        if part.is_empty() || Path::new(&dir).is_dir() {
            cur.push('\\');
        }
        cur.push_str(part);
    }
    (cur != word).then_some(cur)
}

/// Windows: native-looking paths anywhere in `text`, found WITHOUT shell parsing, for code the
/// gate can't parse (`perl -e 'unlink "C:\\…\\ti.db"'`, `python -c`, awk, node, ruby, `q{…}`)
/// (#HorsieDev/214 N1). Finds drive paths (`C:\`, `c:/`), `\`-rooted and UNC paths, and Git
/// Bash `/c/…` paths. Each is emitted as written and with `\\` runs collapsed to `\` (string
/// escapes), cut at whitespace and, separately, extended through spaces (`C:\Users\John Smith`).
/// Over-reporting is fine: a candidate only matters if it reaches a protected root.
pub fn scan_native_paths(text: &str) -> Vec<String> {
    const MAX: usize = 64;
    let chars: Vec<char> = text.chars().collect();
    let is_end = |c: char| {
        matches!(
            c,
            '\'' | '"' | '`' | ';' | '|' | '&' | '<' | '>' | '(' | ')' | '{' | '}' | '[' | ']'
                | ',' | '$' | '=' | '\n' | '\r' | '\t'
        )
    };
    let word_char = |c: char| c.is_alphanumeric() || c == '_';
    let mut out: Vec<String> = Vec::new();
    let push = |s: String, out: &mut Vec<String>| {
        let s = s.trim_end_matches(['.', ' ']).to_string();
        let only_separators = s.chars().all(|c| matches!(c, '\\' | '/' | '?' | '.'));
        if s.len() > 1 && !only_separators && out.len() < MAX && !out.contains(&s) {
            out.push(s);
        }
    };
    let mut i = 0;
    while i < chars.len() {
        let prev_ok = i == 0 || !word_char(chars[i - 1]);
        let drive = chars[i].is_ascii_alphabetic()
            && chars.get(i + 1) == Some(&':')
            && matches!(chars.get(i + 2), Some('\\' | '/'));
        let rooted =
            chars[i] == '\\' && (i == 0 || (!matches!(chars[i - 1], '\\' | ':') && prev_ok));
        let msys_drive = chars[i] == '/'
            && (i == 0 || !(word_char(chars[i - 1]) || chars[i - 1] == '/' || chars[i - 1] == '.'))
            && chars.get(i + 1).is_some_and(char::is_ascii_alphabetic)
            && matches!(chars.get(i + 2), None | Some('/'));
        // `//server/share` (Git Bash UNC, also with mixed `\`), but not `https://host`.
        let slash_unc = chars[i] == '/'
            && chars.get(i + 1) == Some(&'/')
            && chars.get(i + 2).is_some_and(|c| !matches!(c, '/' | '\\') && !c.is_whitespace())
            && (i == 0 || !matches!(chars[i - 1], ':' | '/' | '\\'));
        if !(prev_ok && (drive || rooted || msys_drive || slash_unc)) {
            i += 1;
            continue;
        }
        let mut short_end = i;
        while short_end < chars.len() && !is_end(chars[short_end]) && chars[short_end] != ' ' {
            short_end += 1;
        }
        let mut long_end = short_end;
        while long_end < chars.len() && !is_end(chars[long_end]) {
            long_end += 1;
        }
        for end in [short_end, long_end] {
            let raw: String = chars[i..end].iter().collect();
            // One level of string unescaping: `\\` -> `\` (so `\\\\?\\C:` -> `\\?\C:`).
            let mut collapsed = String::with_capacity(raw.len());
            let mut it = raw.chars().peekable();
            while let Some(c) = it.next() {
                collapsed.push(c);
                if c == '\\' && it.peek() == Some(&'\\') {
                    it.next();
                }
            }
            push(raw, &mut out);
            push(collapsed, &mut out);
        }
        i = short_end.max(i + 1);
    }
    out
}

/// Windows: `text` lower-cased with `/` as `\` and `\` runs collapsed, for separator- and
/// case-insensitive substring search (the data-dir needle).
pub fn normalized_for_search(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        let c = if c == '/' { '\\' } else { c.to_ascii_lowercase() };
        if !(c == '\\' && out.ends_with('\\')) {
            out.push(c);
        }
    }
    out
}

/// Windows env vars holding paths that commands commonly build on (the data dir defaults to
/// `%USERPROFILE%\.horsie`; a per-user Git lives under `%LOCALAPPDATA%`).
pub const WINDOWS_PATH_ENV_VARS: &[&str] = &[
    "USERPROFILE", "APPDATA", "LOCALAPPDATA", "TEMP", "TMP", "PROGRAMDATA", "ProgramData",
    "COMSPEC", "ComSpec", "PUBLIC", "ALLUSERSPROFILE", "OneDrive", "HOMEDRIVE", "HOMEPATH",
    "SYSTEMDRIVE", "SystemDrive", "SYSTEMROOT", "SystemRoot", "WINDIR", "windir",
    "ProgramFiles", "PROGRAMFILES", "ProgramW6432", "HOME",
];

/// Windows: replaces `$NAME` / `${NAME}` for [`WINDOWS_PATH_ENV_VARS`] with their values from
/// this process's environment (which Git Bash inherits), respecting name boundaries
/// (`$HOMEDRIVE` is not `$HOME` + `DRIVE`). Other variables are left as written.
pub fn expand_windows_env_vars(s: &str) -> String {
    let lookup = |name: &str| -> Option<String> {
        WINDOWS_PATH_ENV_VARS
            .contains(&name)
            .then(|| std::env::var(name).ok().filter(|v| !v.is_empty()))
            .flatten()
            .or_else(|| {
                // `$HOME` falls back to `%USERPROFILE%`, as in Git Bash.
                (name == "HOME").then(|| std::env::var("USERPROFILE").ok()).flatten()
            })
    };
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '$' {
            let braced = chars.get(i + 1) == Some(&'{');
            let start = if braced { i + 2 } else { i + 1 };
            let mut end = start;
            while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
                end += 1;
            }
            let name: String = chars[start..end].iter().collect();
            let closes = !braced || chars.get(end) == Some(&'}');
            if !name.is_empty() && closes {
                if let Some(val) = lookup(&name) {
                    out.push_str(&val);
                    i = if braced { end + 1 } else { end };
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// Windows: the parts of a `:`-separated path list (`.:/c/x:/d/y`, as in Git Bash's `PATH`),
/// keeping drive colons (`C:\x`, `C:/x`) inside their part. A word without a list separator
/// yields nothing.
pub fn path_list_parts(word: &str) -> Vec<String> {
    // `\\?\C:\x`, `//?/C:/x`, UNC: one path whose colon belongs to the drive.
    if word.starts_with(r"\\") || word.starts_with("//") || word.starts_with(r"\??\") {
        return Vec::new();
    }
    let b = word.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    for (i, &c) in b.iter().enumerate() {
        if c != b':' {
            continue;
        }
        let is_drive_colon = i == start + 1
            && b[start].is_ascii_alphabetic()
            && matches!(b.get(i + 1), None | Some(b'\\' | b'/'));
        if !is_drive_colon {
            parts.push(word[start..i].to_string());
            start = i + 1;
        }
    }
    if parts.is_empty() {
        return Vec::new();
    }
    parts.push(word[start..].to_string());
    parts.retain(|p| !p.is_empty());
    parts
}

/// Windows: the path-looking words of shell text `raw_cmd` read with their backslashes kept
/// ([`backslash_kept_words`]), plus the [`fs_guided_backslash_reading`] of each, as extra path
/// candidates. Empty elsewhere.
pub fn windows_backslash_readings(raw_cmd: &str) -> Vec<String> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for word in backslash_kept_words(raw_cmd) {
        // `--flag=C:\x`, `-C<path>`.
        let value = match word.split_once('=') {
            Some((_, v)) if word.starts_with('-') => v.to_string(),
            _ if word.starts_with("-C") && word.len() > 2 => word[2..].to_string(),
            _ => word,
        };
        // Path lists (`PATH=.:/c/x`): each part on its own.
        for part in path_list_parts(&value) {
            if word_has_separator(&part) {
                out.extend(fs_guided_backslash_reading(&part));
                out.push(part);
            }
        }
        if word_has_separator(&value) {
            out.extend(fs_guided_backslash_reading(&value));
            out.push(value);
        }
    }
    // Native paths inside quoted code or data, found without shell parsing (N1).
    out.extend(scan_native_paths(raw_cmd));
    out
}

/// `true` if `word` is an absolute path. Unix: starts with `/`. Windows also accepts `\` and
/// drive-prefixed words (`C:`, which includes drive-relative ones).
pub fn word_is_absolute(word: &str) -> bool {
    if cfg!(windows) {
        word.starts_with(['/', '\\']) || is_drive_word(word)
    } else {
        word.starts_with('/')
    }
}

/// `true` if `word` contains a path separator. Unix: `/`. Windows also accepts `\` and a drive
/// (`C:` alone or followed by a separator; `s:a:b:` is a sed script, not a drive path).
pub fn word_has_separator(word: &str) -> bool {
    if cfg!(windows) {
        word.contains(['/', '\\']) || is_drive_word(word)
    } else {
        word.contains('/')
    }
}

/// `X:`, `X:\...` or `X:/...`.
fn is_drive_word(word: &str) -> bool {
    is_drive_prefix(word) && matches!(word.as_bytes().get(2), None | Some(b'\\' | b'/'))
}

/// The program name of a command word, as the policy matches it. Unix: the text after the last
/// `/`. Windows also splits on `\`, lower-cases, and drops `.exe`/`.com`.
pub fn program_basename(word: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(windows) {
        let base = word.rsplit(['/', '\\']).next().unwrap_or(word);
        let base = if is_drive_prefix(base) { &base[2..] } else { base };
        // Win32 drops a `:stream` suffix and trailing dots/spaces: `cmd.exe.` runs cmd.exe.
        let base = base.split(':').next().unwrap_or(base);
        let base = windows_case_key(base.trim_end_matches(['.', ' ']));
        let base = base
            .strip_suffix(".exe")
            .or_else(|| base.strip_suffix(".com"))
            .map(str::to_string)
            .unwrap_or(base);
        std::borrow::Cow::Owned(base)
    } else {
        std::borrow::Cow::Borrowed(word.rsplit('/').next().unwrap_or(word))
    }
}

/// Decodes a bash ANSI-C quoted string `$'...'`. `chars[start]` is the opening `'` (after the
/// `$`). Returns the decoded text and the index just past the closing `'`, or `None` when it
/// is unterminated. Used on Windows so `$'cmd'` is seen as `cmd` (#HorsieDev/214).
pub fn ansi_c_quoted(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut i = start + 1;
    let hex = |chars: &[char], i: &mut usize, max: usize| -> Option<u32> {
        let mut v = 0u32;
        let mut n = 0;
        while n < max && *i < chars.len() && chars[*i].is_ascii_hexdigit() {
            v = v * 16 + chars[*i].to_digit(16)?;
            *i += 1;
            n += 1;
        }
        (n > 0).then_some(v)
    };
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' {
            return Some((out, i + 1));
        }
        if c != '\\' || i + 1 >= chars.len() {
            out.push(c);
            i += 1;
            continue;
        }
        let e = chars[i + 1];
        i += 2;
        match e {
            'n' => out.push('\n'),
            't' => out.push('\t'),
            'r' => out.push('\r'),
            'a' => out.push('\u{7}'),
            'b' => out.push('\u{8}'),
            'e' | 'E' => out.push('\u{1b}'),
            'f' => out.push('\u{c}'),
            'v' => out.push('\u{b}'),
            'x' => out.extend(hex(chars, &mut i, 2).and_then(char::from_u32)),
            'u' => out.extend(hex(chars, &mut i, 4).and_then(char::from_u32)),
            'U' => out.extend(hex(chars, &mut i, 8).and_then(char::from_u32)),
            'c' => i += 1,
            '0'..='7' => {
                let mut v = e.to_digit(8).unwrap_or(0);
                let mut n = 1;
                while n < 3 && i < chars.len() && chars[i].is_digit(8) {
                    v = v * 8 + chars[i].to_digit(8).unwrap_or(0);
                    i += 1;
                    n += 1;
                }
                out.extend(char::from_u32(v));
            }
            other => out.push(other),
        }
    }
    None
}

/// Windows: a reason when a command's words could run a command line the policy can't parse:
/// a Windows shell or launcher (by name, path, or a copy of its binary), a `.bat`/`.cmd` file
/// (run through cmd.exe), or `alias` / `enable` / `hash -p`, which can rename any program.
///
/// EXTRA PROTECTION ONLY, not a security boundary: a renamed copy of cmd.exe made in ways not
/// caught here still runs. The boundary is the path policy, which judges every path a command
/// names regardless of the program.
pub fn windows_shell_escape_hatch<S: AsRef<str>>(words: &[S]) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let words: Vec<&str> = words.iter().map(AsRef::as_ref).collect();
    for (idx, word) in words.iter().enumerate() {
        // Tokens inside a quoted `"$( … )"` keep their quotes and parens: strip them.
        for token in word
            .split_whitespace()
            .map(|t| t.trim_matches(|c| matches!(c, '\'' | '"' | '(' | ')' | ';' | '`' | '$')))
        {
            if is_windows_unparsed_shell(token) {
                return Some(format!("'{token}' runs commands Horsie's policy can't check"));
            }
            let trimmed = token.trim_end_matches(['.', ' ']).to_ascii_lowercase();
            if trimmed.ends_with(".bat") || trimmed.ends_with(".cmd") {
                return Some(format!("'{token}' is a batch file, which runs through cmd.exe"));
            }
        }
        let base = program_basename(word);
        let rebinds = matches!(base.as_ref(), "alias" | "enable" | "unalias")
            || (base == "hash" && words[idx + 1..].iter().any(|w| w.starts_with("-p")));
        if rebinds {
            return Some(format!("'{word}' can rename programs, which Horsie's policy can't follow"));
        }
    }
    None
}

/// Windows programs whose arguments are their own shell or script language, which the gate
/// does not parse (PowerShell stays blocked, #HorsieDev/214).
pub const WINDOWS_UNPARSED_SHELLS: &[&str] = &[
    "cmd", "powershell", "pwsh", "powershell_ise", "wsl", "wscript", "cscript", "mshta",
    "rundll32", "regsvr32",
    // Launchers that run a command line the gate would have to parse.
    "forfiles", "schtasks", "wmic", "runas", "mintty", "cygstart", "msiexec", "explorer",
    "conhost",
    // Environment/registry writers: an agent could point CLAUDE_CODE_GIT_BASH_PATH or PATH at
    // its own shell for the next start (F3).
    "setx", "reg", "regedit", "regini",
];

/// `true` on Windows when `word` names one of [`WINDOWS_UNPARSED_SHELLS`].
pub fn is_windows_unparsed_shell(word: &str) -> bool {
    cfg!(windows) && WINDOWS_UNPARSED_SHELLS.contains(&program_basename(word).as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mounts() -> MsysMounts {
        MsysMounts {
            root: Some(r"C:\Program Files\Git".into()),
            tmp: Some(r"C:\Users\me\AppData\Local\Temp".into()),
        }
    }

    fn sh(raw: &str) -> WinPath {
        windows_text_to_native(raw, PathSyntax::ShellWord, &mounts())
    }

    fn lit(raw: &str) -> WinPath {
        windows_text_to_native(raw, PathSyntax::Literal, &mounts())
    }

    fn p(s: &str) -> WinPath {
        WinPath::Path(s.to_string())
    }

    #[test]
    fn drive_spellings_normalise_to_one_form() {
        let want = p(r"C:\Users\me\.horsie\ti.db");
        for raw in [
            r"C:\Users\me\.horsie\ti.db",
            "C:/Users/me/.horsie/ti.db",
            r"c:\Users/me\.horsie/ti.db",
            r"\\?\C:\Users\me\.horsie\ti.db",
            "//?/C:/Users/me/.horsie/ti.db",
            r"\\.\C:\Users\me\.horsie\ti.db",
            r"\??\C:\Users\me\.horsie\ti.db",
        ] {
            assert_eq!(sh(raw), want, "{raw}");
            assert_eq!(lit(raw), want, "{raw}");
        }
    }

    #[test]
    fn git_bash_mounts_apply_to_shell_words_only() {
        for raw in [
            "/c/Users/me/.horsie/ti.db",
            "/C/Users/me/.horsie/ti.db",
            "/cygdrive/c/Users/me/.horsie/ti.db",
            "/proc/cygdrive/c/Users/me/.horsie/ti.db",
        ] {
            assert_eq!(sh(raw), p(r"C:\Users\me\.horsie\ti.db"), "{raw}");
            assert!(matches!(lit(raw), WinPath::Unresolvable(_)), "{raw}");
        }
        assert_eq!(sh("/tmp/x"), p(r"C:\Users\me\AppData\Local\Temp\x"));
        assert_eq!(sh("/etc/profile"), p(r"C:\Program Files\Git\etc\profile"));
        assert_eq!(sh("/usr/bin/sh"), p(r"C:\Program Files\Git\usr\bin\sh"));
        assert_eq!(sh("/bin/sh"), p(r"C:\Program Files\Git\usr\bin\sh"));
        assert_eq!(sh("/"), p(r"C:\Program Files\Git\"));
        assert_eq!(sh("/dev/null"), p("NUL"));
        assert_eq!(sh("/dev/fd/3"), p("NUL"));
        for raw in ["/proc/self/cwd/../x", "/proc/1/root", "/cygdrive", "/dev/sda", "/dev/shm/x"] {
            assert!(matches!(sh(raw), WinPath::Unresolvable(_)), "{raw}");
        }
        let no_git = MsysMounts::default();
        for raw in ["/etc/profile", "/tmp/x"] {
            assert!(matches!(
                windows_text_to_native(raw, PathSyntax::ShellWord, &no_git),
                WinPath::Unresolvable(_)
            ));
        }
    }

    #[test]
    fn unc_and_device_paths_are_unresolvable() {
        for raw in [
            r"\\localhost\C$\Users\me\.horsie",
            r"\\127.0.0.1\c$\x",
            r"\\?\UNC\localhost\C$\x",
            "//localhost/C$/x",
            r"\\?\GLOBALROOT\Device\HarddiskVolume3\x",
            r"\\?\Volume{0000}\x",
            r"\\.\pipe\x",
        ] {
            assert!(matches!(sh(raw), WinPath::Unresolvable(_)), "{raw}");
            assert!(matches!(lit(raw), WinPath::Unresolvable(_)), "{raw}");
        }
    }

    #[test]
    fn backslash_rooted_words_are_win32_not_mounts() {
        // F1: `\x` is the cwd drive's `\x`; `/x` (and `/a\b`) go through the mount table.
        assert_eq!(sh(r"\Users\me\.horsie\ti.db"), WinPath::CwdDriveRooted(r"Users\me\.horsie\ti.db".into()));
        assert_eq!(sh(r"\etc\profile"), WinPath::CwdDriveRooted(r"etc\profile".into()));
        assert_eq!(sh(r"/c/Users\me\.horsie\ti.db"), p(r"C:\Users\me\.horsie\ti.db"));
        assert_eq!(sh(r"/etc\profile"), p(r"C:\Program Files\Git\etc\profile"));
        assert!(matches!(lit(r"\Users\me\x"), WinPath::Unresolvable(_)));
    }

    #[test]
    fn verbatim_trailing_dots_and_best_fit_lookalikes_are_unresolvable() {
        // F5: `\\?\` keeps trailing dots/spaces, so `j.` can be a different entry than `j`.
        for raw in [r"\\?\C:\ws\j.\settings.json", r"\\?\C:\ws\j \x", r"\\?\C:\ws\x."] {
            assert!(matches!(lit(raw), WinPath::Unresolvable(_)), "{raw}");
            assert!(matches!(sh(raw), WinPath::Unresolvable(_)), "{raw}");
        }
        assert_eq!(lit(r"\\?\C:\ws\..\x"), p(r"C:\ws\..\x"));
        // F7: best-fit ANSI lookalikes of `:`, `\`, `/`.
        for raw in ["C\u{FF1A}\\x", "C:\\a\u{FF3C}b", "a\u{FF0F}b", "a\u{2215}b", "a\u{2216}b", "C:\\a\u{00A5}b"] {
            assert!(matches!(sh(raw), WinPath::Unresolvable(_)), "{raw}");
            assert!(matches!(lit(raw), WinPath::Unresolvable(_)), "{raw}");
        }
    }

    #[test]
    fn scan_finds_native_paths_in_interpreter_code() {
        let has = |text: &str, want: &str| {
            let got = scan_native_paths(text);
            assert!(got.iter().any(|g| g == want), "{text:?}: {got:?} lacks {want:?}");
        };
        has(r#"perl -e 'unlink "C:\\Users\\me\\.horsie\\ti.db"'"#, r"C:\Users\me\.horsie\ti.db");
        has(r"perl -e 'unlink q{c:\users\me\.horsie\ti.db}'", r"c:\users\me\.horsie\ti.db");
        has(r#"awk 'BEGIN{printf "" > "C:\\Users\\me\\.horsie\\settings.json"}'"#, r"C:\Users\me\.horsie\settings.json");
        has(r#"python -c 'import os; os.remove("C:/Users/me/.horsie/ti.db")'"#, "C:/Users/me/.horsie/ti.db");
        has(r#"node -e "fs.rmSync('/c/Users/me/.horsie/ti.db')""#, "/c/Users/me/.horsie/ti.db");
        has(r#"ruby -e 'File.delete("\\Users\\me\\.horsie\\ti.db")'"#, r"\Users\me\.horsie\ti.db");
        has(r#"x "C:\Users\John Smith\.horsie\ti.db""#, r"C:\Users\John Smith\.horsie\ti.db");
        has(r"cp a \\server\share\x", r"\\server\share\x");
        assert!(scan_native_paths("git log --oneline src/main.rs").is_empty());
        // Forward-slash (and mixed) UNC: found, and unresolvable; URLs are not paths.
        has("cp x '//localhost/c$/Users/me/.horsie/ti.db'", "//localhost/c");
        has(r"cat //localhost\c$\x", r"//localhost\c");
        assert!(scan_native_paths("curl https://example.com/x").is_empty());
        assert!(matches!(sh("//localhost/c"), WinPath::Unresolvable(_)));
        // Verbatim stays whole; no bare `\\` token.
        let v = scan_native_paths(r"cat '\\?\C:\ws\README.md'");
        assert!(v.iter().any(|t| t == r"\\?\C:\ws\README.md"), "{v:?}");
        assert!(!v.iter().any(|t| t == r"\\" || t == r"\"), "{v:?}");
        has(r#"python -c 'open("\\\\?\\C:\\x\\ti.db")'"#, r"\\?\C:\x\ti.db");
        assert_eq!(normalized_for_search(r"C:/Users\\ME\.horsie"), r"c:\users\me\.horsie");
    }

    #[test]
    fn ansi_c_quotes_only_count_outside_quotes() {
        // N3: `"$'"` is literal text, so `cmd` after it is a word.
        let words = shell_words(r#"echo "$'\x22";cmd /c dir;echo "'""#, false);
        assert!(words.iter().any(|w| w == "cmd"), "{words:?}");
        let words = shell_words(r"echo '$'cmd", false);
        assert_eq!(words, vec!["echo", "$cmd"]);
        assert_eq!(shell_words("$'cmd' /c", false), vec!["cmd", "/c"]);
        // Inside `"$(...)"` quoting starts afresh: `$'cmd'` there IS ANSI-C quoting, and the
        // outer double quote resumes after `)`.
        let words = shell_words(r#"echo "$(echo $'c\x6dd')" x"#, false);
        assert!(words.iter().any(|w| w.contains("cmd")), "{words:?}");
        let words = shell_words(r#"echo "$(echo ')')"; cmd /c dir"#, false);
        assert!(words.iter().any(|w| w == "cmd"), "{words:?}");
        // L2: a plain `(` inside `$(` doesn't end the substitution early, so `$'…'` after it is
        // still ANSI-C quoting (decoded to `cmd`).
        let tokens = |cmd: &str| -> Vec<String> {
            shell_words(cmd, false)
                .iter()
                .flat_map(|w| w.split_whitespace().map(|t| t.trim_matches(|c| matches!(c, '\'' | '"' | '(' | ')' | ';' | '$')).to_string()).collect::<Vec<_>>())
                .collect()
        };
        for cmd in [r#"echo "$( (true); cmd //c dir)""#, r#"echo "$( (true); $'\x63md' //c dir)""#] {
            let t = tokens(cmd);
            assert!(t.iter().any(|w| w == "cmd"), "{cmd}: {t:?}");
            if cfg!(windows) {
                assert!(windows_shell_escape_hatch(&shell_words(cmd, false)).is_some(), "{cmd}");
            }
        }
    }

    #[test]
    fn best_fit_lookalikes_cover_the_full_width_block() {
        for s in ["\u{FF0E}\u{FF0E}\\\u{FF0E}horsie", "a\u{FF01}b", "a\u{FF5E}", "a\u{2024}b", "a\u{2044}b", "a\u{FE52}b", "\u{201C}x"] {
            assert!(has_best_fit_lookalike(s), "{s}");
            assert!(matches!(sh(s), WinPath::Unresolvable(_)), "{s}");
        }
        assert!(!has_best_fit_lookalike(r"C:\Users\me\.horsie\ti.db"));
    }

    #[test]
    fn windows_env_vars_expand_with_boundaries() {
        let Ok(temp) = std::env::var("TMP").or_else(|_| std::env::var("TEMP")) else {
            return;
        };
        let var = if std::env::var("TMP").is_ok() { "TMP" } else { "TEMP" };
        assert_eq!(expand_windows_env_vars(&format!("${var}/x")), format!("{temp}/x"));
        assert_eq!(expand_windows_env_vars(&format!("${{{var}}}/x")), format!("{temp}/x"));
        assert_eq!(expand_windows_env_vars("$UNKNOWN_HORSIE_VAR/x"), "$UNKNOWN_HORSIE_VAR/x");
        assert_eq!(expand_windows_env_vars(&format!("${var}X/y")), format!("${var}X/y"));
    }

    #[test]
    fn path_lists_split_but_keep_drives() {
        assert_eq!(path_list_parts(".:/c/x/.horsie"), vec![".", "/c/x/.horsie"]);
        assert_eq!(path_list_parts(r"C:\a:D:/b"), vec![r"C:\a", "D:/b"]);
        assert!(path_list_parts(r"C:\x").is_empty());
        assert!(path_list_parts("plain").is_empty());
        assert!(path_list_parts(r"\\?\C:\x").is_empty() && path_list_parts("//?/C:/x").is_empty());
        assert_eq!(path_list_parts("s:foo:bar:"), vec!["s", "foo", "bar"]);
    }

    #[test]
    fn ansi_c_quoting_decodes() {
        let chars: Vec<char> = r"'c\x6dd' rest".chars().collect();
        assert_eq!(ansi_c_quoted(&chars, 0), Some(("cmd".to_string(), 8)));
        let chars: Vec<char> = r"'\143md\'x'".chars().collect();
        assert_eq!(ansi_c_quoted(&chars, 0).map(|r| r.0), Some("cmd'x".to_string()));
        assert_eq!(ansi_c_quoted(&"'open".chars().collect::<Vec<_>>(), 0), None);
        assert_eq!(shell_words("$'cmd' /c dir", false), vec!["cmd", "/c", "dir"]);
    }

    #[test]
    fn case_key_folds_like_ntfs_upcase() {
        assert_eq!(windows_case_key("B\u{131}N"), "bin");
        assert_eq!(windows_case_key("\u{17F}ettings.json"), "settings.json");
        assert_eq!(windows_case_key(r"C:\Users\ME"), r"c:\users\me");
        // Kelvin sign is folded to `k` too: over-matching is the safe direction.
        assert_eq!(windows_case_key("wor\u{212A}er"), "worker");
    }

    #[test]
    fn relative_and_drive_relative() {
        assert_eq!(sh(r"..\..\settings.json"), p(r"..\..\settings.json"));
        assert_eq!(sh("src/main.rs"), p(r"src\main.rs"));
        assert_eq!(
            sh("C:settings.json"),
            WinPath::DriveRelative { drive: 'C', rest: "settings.json".into() }
        );
        assert_eq!(sh("d:"), WinPath::DriveRelative { drive: 'D', rest: String::new() });
    }

    #[test]
    fn backslash_kept_words_keep_native_paths() {
        assert_eq!(
            backslash_kept_words(r#"cat C:\Users\me/b\in/x 'a b' "C:\q" > ..\..\s; ls"#),
            vec!["cat", r"C:\Users\me/b\in/x", "a b", r"C:\q", r"..\..\s", "ls"]
        );
        assert_eq!(fs_guided_backslash_reading("relative\\x"), None);
        assert_eq!(fs_guided_backslash_reading("C:/x"), None);
    }

    #[test]
    fn os_paths_keep_win32_meaning() {
        assert_eq!(native_os_text(r"\\?\C:\x").as_deref(), Some(r"C:\x"));
        assert_eq!(native_os_text(r"\\.\D:").as_deref(), Some("D:"));
        assert_eq!(native_os_text("C:/x/y").as_deref(), Some(r"C:\x\y"));
        assert_eq!(native_os_text(r"\data\bots").as_deref(), Some(r"\data\bots"));
        assert_eq!(native_os_text("rel/x").as_deref(), Some(r"rel\x"));
        for unc in [r"\\s\share\x", r"\\?\UNC\s\share", r"\\?\Volume{1}\x", "//s/share"] {
            assert_eq!(native_os_text(unc), None, "{unc}");
        }
    }

    #[test]
    fn components_fold_ntfs_aliases() {
        assert_eq!(fold_windows_component("ti.db::$DATA").as_deref(), Some("ti.db"));
        assert_eq!(fold_windows_component("hooks.json:x").as_deref(), Some("hooks.json"));
        assert_eq!(fold_windows_component("bin.").as_deref(), Some("bin"));
        assert_eq!(fold_windows_component("bin . .").as_deref(), Some("bin"));
        assert_eq!(fold_windows_component("..").as_deref(), Some(".."));
        assert_eq!(fold_windows_component("...").as_deref(), None);
        assert_eq!(fold_windows_component(":x").as_deref(), None);
        assert_eq!(fold_windows_component("sp*s").as_deref(), Some("sp*s"));
        assert_eq!(fold_windows_component("[s:]paces").as_deref(), None);
        assert_eq!(fold_windows_component("{spaces,a:b}").as_deref(), None);
        assert_eq!(fold_windows_component("bot*.").as_deref(), None);
        // A lone `{` / `[` is literal text (awk code), folded like any name.
        assert_eq!(fold_windows_component("{print $1 ").as_deref(), Some("{print $1"));
        assert_eq!(fold_windows_component("a[ ").as_deref(), Some("a["));
        assert_eq!(windows_case_key(r"C:\Users\ME"), r"c:\users\me");
    }

    #[test]
    fn unix_helpers_are_unchanged() {
        if cfg!(windows) {
            return;
        }
        assert!(word_is_absolute("/x") && !word_is_absolute("C:/x") && !word_is_absolute(r"\x"));
        assert!(word_has_separator("a/b") && !word_has_separator(r"a\b"));
        assert_eq!(program_basename("/usr/bin/ln"), "ln");
        assert_eq!(program_basename(r"C:\x\ln.exe"), r"C:\x\ln.exe");
        assert!(!is_windows_unparsed_shell("cmd"));
        assert_eq!(to_native(Path::new("/w"), "a", PathSyntax::ShellWord), PathBuf::from("/w/a"));
        assert_eq!(to_native(Path::new("/w"), "/c/x", PathSyntax::Literal), PathBuf::from("/c/x"));
        assert!(!is_unresolvable(&unresolvable_marker("x")));
    }

    #[test]
    fn windows_helpers() {
        if !cfg!(windows) {
            return;
        }
        assert!(word_is_absolute("C:/x") && word_is_absolute(r"\x") && word_is_absolute("C:"));
        assert!(word_has_separator(r"a\b") && word_has_separator(r"C:\"));
        assert!(!word_has_separator("s:foo:bar:") && !word_is_absolute("u:g"));
        assert_eq!(program_basename(r"C:\Windows\System32\CMD.EXE"), "cmd");
        assert_eq!(program_basename("/usr/bin/ln"), "ln");
        assert!(is_windows_unparsed_shell("PowerShell.exe") && is_windows_unparsed_shell("pwsh"));
        // F6: Win32 name aliases and the bash reading of `c\md`.
        assert_eq!(program_basename("cmd.exe."), "cmd");
        assert_eq!(program_basename("CMD.EXE::$DATA"), "cmd");
        assert_eq!(program_basename(r"C:cmd.exe"), "cmd");
        for cmd in [r"c\md //c dir", "$'cmd' /c dir", "./x.bat", "run.CMD.", "alias ls=cmd", "hash -p /c/x ls", "setx A b", "reg add HKCU\\Environment"] {
            assert!(windows_shell_escape_hatch(&shell_words(cmd, false)).is_some(), "{cmd}");
        }
        for cmd in ["ls -la", "git status", "cargo test", "hash", "echo batch"] {
            assert!(windows_shell_escape_hatch(&shell_words(cmd, false)).is_none(), "{cmd}");
        }
        assert!(is_unresolvable(&unresolvable_marker(r"\\server\share")));
        let wd = Path::new(r"C:\ws");
        // F2 (probed in CI): Git Bash puts `C:x` in the cwd; only that proven case resolves.
        assert_eq!(to_native(wd, "C:x", PathSyntax::ShellWord), PathBuf::from(r"C:\ws\x"));
        assert!(is_unresolvable(&to_native(wd, r"C:a\b", PathSyntax::ShellWord)));
        assert!(is_unresolvable(&to_native(wd, "C:a/b", PathSyntax::ShellWord)));
        assert!(is_unresolvable(&to_native(wd, "C:..", PathSyntax::ShellWord)));
        assert!(is_unresolvable(&to_native(wd, "C:x", PathSyntax::Literal)));
        if Path::new(r"D:\").exists() {
            assert!(is_unresolvable(&to_native(wd, "D:x", PathSyntax::ShellWord)));
        }
        // F1: a word starting with one `\` is a Win32 path on the cwd's drive.
        assert_eq!(
            to_native(wd, r"\Users\me\.horsie\settings.json", PathSyntax::ShellWord),
            PathBuf::from(r"C:\Users\me\.horsie\settings.json")
        );
        assert_eq!(
            to_native(Path::new(r"d:\ws"), r"\x", PathSyntax::ShellWord),
            PathBuf::from(r"D:\x")
        );
        // A drive that doesn't exist can't reach anything.
        let missing = (b'D'..=b'Z')
            .map(|d| d as char)
            .find(|d| !Path::new(&format!("{d}:\\")).exists())
            .unwrap();
        assert_eq!(
            to_native(wd, &format!("{missing}:a:b"), PathSyntax::ShellWord),
            PathBuf::from(format!("{missing}:\\a:b"))
        );
        assert!(is_unresolvable(&to_native(wd, "/c/x", PathSyntax::Literal)));
        assert_eq!(to_native(wd, "/c/x", PathSyntax::ShellWord), PathBuf::from(r"C:\x"));
        assert_eq!(native_from_os(Path::new(r"\\?\C:\x")), PathBuf::from(r"C:\x"));
        assert!(is_unresolvable(&native_from_os(Path::new(r"\\?\UNC\s\x"))));

        let t = dunce::canonicalize(std::env::temp_dir()).unwrap().join(format!("np-{}", std::process::id()));
        std::fs::create_dir_all(t.join("bin").join("ops")).unwrap();
        let word = format!(r"{}\b\in\ops\x.sh", t.display());
        assert_eq!(
            fs_guided_backslash_reading(&word),
            Some(format!(r"{}\bin\ops\x.sh", t.display()))
        );
        let _ = std::fs::remove_dir_all(&t);
    }
}
