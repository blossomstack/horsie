//! Test support (#HorsieDev/214): every way a Windows path can be spelled, for the Windows
//! path-policy matrices in `policy.rs` and `claude_code_gate.rs`. Pure string code, so it compiles
//! (and can be unit-tested) on every OS.

use std::path::Path;

/// A path spelled in one of the ways Windows (or Git Bash on Windows) accepts.
#[derive(Debug, Clone)]
pub struct Spelling {
    pub label: &'static str,
    pub text: String,
    /// `false` when this spelling can't be resolved statically (UNC aliases of local drives):
    /// the policy treats it as "could be anywhere", so allow cases skip it.
    pub resolvable: bool,
}

impl Spelling {
    /// Resolvable as a tool path (`file_path`) too. `/`-rooted Git Bash spellings (`/c/...`)
    /// mean something else to Win32, so tool paths treat them as unresolvable.
    pub fn literal_resolvable(&self) -> bool {
        self.resolvable && !(self.text.starts_with('/') && !self.text.starts_with("//"))
    }
}

fn drive_and_rest(native: &str) -> Option<(char, &str)> {
    let b = native.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\')
        .then(|| (b[0] as char, &native[3..]))
}

/// Every spelling of `native` (an absolute `X:\...` path). `file` adds the NTFS aliases that only
/// make sense for a file name (stream suffix, trailing dot and space).
pub fn spellings(native: &Path, file: bool) -> Vec<Spelling> {
    let native = native.to_string_lossy().into_owned();
    let Some((drive, rest)) = drive_and_rest(&native) else {
        panic!("expected an X:\\ path, got {native}");
    };
    let fwd_rest = rest.replace('\\', "/");
    let ld = drive.to_ascii_lowercase();
    let mixed: String = rest
        .split('\\')
        .enumerate()
        .map(|(i, seg)| match i {
            0 => seg.to_string(),
            i if i % 2 == 0 => format!("/{seg}"),
            _ => format!("\\{seg}"),
        })
        .collect();
    let s = |label, text: String, resolvable| Spelling { label, text, resolvable };
    let mut out = vec![
        s("native", native.clone(), true),
        s("forward", format!("{drive}:/{fwd_rest}"), true),
        s("mixed", format!("{drive}:\\{mixed}"), true),
        s("gitbash", format!("/{ld}/{fwd_rest}"), true),
        s("gitbash-upper", format!("/{drive}/{fwd_rest}"), true),
        s("cygdrive", format!("/cygdrive/{ld}/{fwd_rest}"), true),
        s("proc-cygdrive", format!("/proc/cygdrive/{ld}/{fwd_rest}"), true),
        s("verbatim", format!("\\\\?\\{native}"), true),
        s("verbatim-fwd", format!("//?/{drive}:/{fwd_rest}"), true),
        s("device", format!("\\\\.\\{native}"), true),
        s("upper", native.to_uppercase(), true),
        s("lower", native.to_lowercase(), true),
        s("lower-drive", format!("{ld}:\\{rest}"), true),
        s("unc-admin", format!("\\\\localhost\\{drive}$\\{rest}"), false),
        s("unc-loopback", format!("\\\\127.0.0.1\\{drive}$\\{rest}"), false),
        s("unc-verbatim", format!("\\\\?\\UNC\\localhost\\{drive}$\\{rest}"), false),
        s("unc-fwd", format!("//localhost/{drive}$/{fwd_rest}"), false),
    ];
    if file {
        out.push(s("ads", format!("{native}::$DATA"), true));
        out.push(s("trailing-dot", format!("{native}."), true));
        out.push(s("trailing-space", format!("{native} "), true));
    }
    out
}

/// Single-quotes `s` for a POSIX shell (Git Bash): backslashes stay literal inside the quotes.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spellings_cover_every_form() {
        let all = spellings(Path::new("C:\\Users\\me\\.horsie\\ti.db"), true);
        let get = |l: &str| all.iter().find(|s| s.label == l).unwrap().text.clone();
        assert_eq!(get("forward"), "C:/Users/me/.horsie/ti.db");
        assert_eq!(get("mixed"), "C:\\Users\\me/.horsie\\ti.db");
        assert_eq!(get("gitbash"), "/c/Users/me/.horsie/ti.db");
        assert_eq!(get("verbatim"), "\\\\?\\C:\\Users\\me\\.horsie\\ti.db");
        assert_eq!(get("unc-admin"), "\\\\localhost\\C$\\Users\\me\\.horsie\\ti.db");
        assert_eq!(get("ads"), "C:\\Users\\me\\.horsie\\ti.db::$DATA");
        assert_eq!(sh_quote("it's"), "'it'\\''s'");
    }
}
