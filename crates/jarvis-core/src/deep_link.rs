use std::fmt;
use std::str::FromStr;

/// Canonical URI scheme for in-app Jarvis deep links.
pub const JARVIS_LINK_SCHEME: &str = "jarvis";

/// Reference to an issue inside a `jarvis://issue/...` deep link.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum IssueRef {
    /// Direct issue identifier (full UUID or unambiguous prefix).
    Id(String),
    /// Per-space sequential issue number (`jarvis://issue/<space_id_or_name>/<number>`).
    SpaceNumber { space: String, number: i64 },
}

/// Strongly typed canonical `jarvis://` in-app deep link.
///
/// Supported canonical forms:
/// - `jarvis://issue/<uuid>`
/// - `jarvis://issue/<space_id_or_name>/<number>`
/// - `jarvis://session/<session_id>`
/// - `jarvis://bot/<bot_id>`
/// - `jarvis://space/<space_id>`
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum JarvisLink {
    Issue(IssueRef),
    Session(String),
    Bot(String),
    Space(String),
}

/// Error returned when parsing a `jarvis://` deep link fails.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum JarvisLinkError {
    #[error("not a jarvis:// link")]
    NotJarvisScheme,
    #[error("missing target in jarvis:// link")]
    MissingTarget,
    #[error("unsupported jarvis:// link type '{0}'")]
    UnknownKind(String),
    #[error("invalid issue number '{0}' (expected a positive integer)")]
    InvalidIssueNumber(String),
    #[error("unexpected extra path segments in jarvis:// link")]
    ExtraPathSegments,
}

impl JarvisLink {
    pub fn issue_id(id: impl Into<String>) -> Self {
        Self::Issue(IssueRef::Id(id.into()))
    }

    pub fn issue_number(space: impl Into<String>, number: i64) -> Self {
        Self::Issue(IssueRef::SpaceNumber {
            space: space.into(),
            number,
        })
    }

    pub fn session(session_id: impl Into<String>) -> Self {
        Self::Session(session_id.into())
    }

    pub fn bot(bot_id: impl Into<String>) -> Self {
        Self::Bot(bot_id.into())
    }

    pub fn space(space_id: impl Into<String>) -> Self {
        Self::Space(space_id.into())
    }

    /// Returns `true` if `raw` starts with the `jarvis://` scheme (case-insensitive).
    ///
    /// External URLs (`https://`, `http://`, `mailto:`, etc.) return `false` so callers
    /// can pass them straight through to the OS browser.
    pub fn is_jarvis_uri(raw: &str) -> bool {
        let trimmed = raw.trim();
        trimmed
            .get(..JARVIS_LINK_SCHEME.len() + 3)
            .map(|prefix| prefix.eq_ignore_ascii_case("jarvis://"))
            .unwrap_or(false)
    }

    /// Attempts to parse `raw` as a `jarvis://` deep link, returning `None` for
    /// non-`jarvis://` URLs (so external links pass through cleanly).
    pub fn try_parse(raw: &str) -> Option<Result<Self, JarvisLinkError>> {
        if !Self::is_jarvis_uri(raw) {
            return None;
        }
        Some(Self::parse(raw))
    }

    /// Parses a `jarvis://` deep link URI into a strongly typed [`JarvisLink`].
    pub fn parse(raw: &str) -> Result<Self, JarvisLinkError> {
        let trimmed = raw.trim();
        if !Self::is_jarvis_uri(trimmed) {
            return Err(JarvisLinkError::NotJarvisScheme);
        }

        let rest = &trimmed[JARVIS_LINK_SCHEME.len() + 3..];
        // Strip optional query string and fragment.
        let path_part = rest.split(['?', '#']).next().unwrap_or("");
        // Strip trailing slashes only (preserve internal empty segments as invalid).
        let path_part = path_part.trim_end_matches('/');
        if path_part.is_empty() {
            return Err(JarvisLinkError::MissingTarget);
        }

        let segments: Vec<&str> = path_part.split('/').collect();
        let kind = segments[0].to_ascii_lowercase();
        let args = &segments[1..];

        match kind.as_str() {
            "issue" => match args {
                [] => Err(JarvisLinkError::MissingTarget),
                [id_raw] => {
                    let id = percent_decode(id_raw).trim().to_string();
                    if id.is_empty() {
                        return Err(JarvisLinkError::MissingTarget);
                    }
                    Ok(Self::Issue(IssueRef::Id(id)))
                }
                [space_raw, num_raw] => {
                    let space = percent_decode(space_raw).trim().to_string();
                    if space.is_empty() {
                        return Err(JarvisLinkError::MissingTarget);
                    }
                    let num_decoded = percent_decode(num_raw);
                    let num_str = num_decoded.trim();
                    let num_str = num_str.strip_prefix('#').unwrap_or(num_str);
                    let number = num_str
                        .parse::<i64>()
                        .map_err(|_| JarvisLinkError::InvalidIssueNumber(num_decoded.clone()))?;
                    if number <= 0 {
                        return Err(JarvisLinkError::InvalidIssueNumber(num_decoded));
                    }
                    Ok(Self::Issue(IssueRef::SpaceNumber { space, number }))
                }
                _ => Err(JarvisLinkError::ExtraPathSegments),
            },
            "session" => match args {
                [] => Err(JarvisLinkError::MissingTarget),
                [id_raw] => {
                    let id = percent_decode(id_raw).trim().to_string();
                    if id.is_empty() {
                        return Err(JarvisLinkError::MissingTarget);
                    }
                    Ok(Self::Session(id))
                }
                _ => Err(JarvisLinkError::ExtraPathSegments),
            },
            "bot" => match args {
                [] => Err(JarvisLinkError::MissingTarget),
                [id_raw] => {
                    let id = percent_decode(id_raw).trim().to_string();
                    if id.is_empty() {
                        return Err(JarvisLinkError::MissingTarget);
                    }
                    Ok(Self::Bot(id))
                }
                _ => Err(JarvisLinkError::ExtraPathSegments),
            },
            "space" => match args {
                [] => Err(JarvisLinkError::MissingTarget),
                [id_raw] => {
                    let id = percent_decode(id_raw).trim().to_string();
                    if id.is_empty() {
                        return Err(JarvisLinkError::MissingTarget);
                    }
                    Ok(Self::Space(id))
                }
                _ => Err(JarvisLinkError::ExtraPathSegments),
            },
            other => Err(JarvisLinkError::UnknownKind(other.to_string())),
        }
    }

    /// Formats this deep link into its canonical `jarvis://...` URI string.
    pub fn to_uri(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for JarvisLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Issue(IssueRef::Id(id)) => {
                write!(f, "{JARVIS_LINK_SCHEME}://issue/{}", percent_encode_segment(id))
            }
            Self::Issue(IssueRef::SpaceNumber { space, number }) => {
                write!(
                    f,
                    "{JARVIS_LINK_SCHEME}://issue/{}/{}",
                    percent_encode_segment(space),
                    number
                )
            }
            Self::Session(id) => {
                write!(f, "{JARVIS_LINK_SCHEME}://session/{}", percent_encode_segment(id))
            }
            Self::Bot(id) => {
                write!(f, "{JARVIS_LINK_SCHEME}://bot/{}", percent_encode_segment(id))
            }
            Self::Space(id) => {
                write!(f, "{JARVIS_LINK_SCHEME}://space/{}", percent_encode_segment(id))
            }
        }
    }
}

impl FromStr for JarvisLink {
    type Err = JarvisLinkError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

fn percent_encode_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b => {
                use fmt::Write;
                let _ = write!(out, "%{b:02X}");
            }
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| input.to_string())
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_format_issue_by_uuid() {
        let uri = "jarvis://issue/7e98922e-1111-2222-3333-444455556666";
        let link = JarvisLink::parse(uri).expect("should parse issue uuid");
        assert_eq!(
            link,
            JarvisLink::Issue(IssueRef::Id(
                "7e98922e-1111-2222-3333-444455556666".to_string()
            ))
        );
        assert_eq!(link.to_uri(), uri);
    }

    #[test]
    fn parse_and_format_issue_by_space_and_number() {
        let uri = "jarvis://issue/Jarvis/42";
        let link = JarvisLink::parse(uri).expect("should parse issue space/number");
        assert_eq!(
            link,
            JarvisLink::Issue(IssueRef::SpaceNumber {
                space: "Jarvis".to_string(),
                number: 42,
            })
        );
        assert_eq!(link.to_uri(), uri);
    }

    #[test]
    fn parse_and_format_issue_with_percent_encoded_space_name() {
        let link = JarvisLink::issue_number("My Workspace", 7);
        assert_eq!(link.to_uri(), "jarvis://issue/My%20Workspace/7");
        let parsed = JarvisLink::parse(&link.to_uri()).expect("round-trip should parse");
        assert_eq!(parsed, link);

        // Also accept percent-encoded leading `#` on issue number.
        let parsed_hash =
            JarvisLink::parse("jarvis://issue/My%20Workspace/%237").expect("should strip #");
        assert_eq!(parsed_hash, link);
    }

    #[test]
    fn parse_and_format_session_bot_space() {
        let sess = JarvisLink::parse("jarvis://session/sess-123").unwrap();
        assert_eq!(sess, JarvisLink::Session("sess-123".to_string()));
        assert_eq!(sess.to_uri(), "jarvis://session/sess-123");

        let bot = JarvisLink::parse("jarvis://bot/bot-abc").unwrap();
        assert_eq!(bot, JarvisLink::Bot("bot-abc".to_string()));
        assert_eq!(bot.to_uri(), "jarvis://bot/bot-abc");

        let space = JarvisLink::parse("jarvis://space/sp-999").unwrap();
        assert_eq!(space, JarvisLink::Space("sp-999".to_string()));
        assert_eq!(space.to_uri(), "jarvis://space/sp-999");
    }

    #[test]
    fn case_insensitive_scheme_and_kind_and_trailing_slash() {
        let link = JarvisLink::parse("  JARVIS://Issue/Jarvis/3/  ").unwrap();
        assert_eq!(link, JarvisLink::issue_number("Jarvis", 3));

        let sess = JarvisLink::parse("Jarvis://SESSION/abc?ref=1#top").unwrap();
        assert_eq!(sess, JarvisLink::session("abc"));
    }

    #[test]
    fn external_urls_pass_through() {
        for url in [
            "https://example.com/issue/1",
            "http://localhost:8080",
            "mailto:user@example.com",
            "file:///tmp/readme.md",
            "ftp://example.com/file",
            "not-a-url",
            "",
        ] {
            assert!(!JarvisLink::is_jarvis_uri(url), "should not match: {url}");
            assert!(
                JarvisLink::try_parse(url).is_none(),
                "try_parse should return None for external URL: {url}"
            );
            assert_eq!(
                JarvisLink::parse(url),
                Err(JarvisLinkError::NotJarvisScheme),
                "parse should return NotJarvisScheme for: {url}"
            );
        }
    }

    #[test]
    fn invalid_jarvis_uris_return_typed_errors() {
        assert_eq!(
            JarvisLink::parse("jarvis://"),
            Err(JarvisLinkError::MissingTarget)
        );
        assert_eq!(
            JarvisLink::parse("jarvis://issue"),
            Err(JarvisLinkError::MissingTarget)
        );
        assert_eq!(
            JarvisLink::parse("jarvis://issue/"),
            Err(JarvisLinkError::MissingTarget)
        );
        assert_eq!(
            JarvisLink::parse("jarvis://session/"),
            Err(JarvisLinkError::MissingTarget)
        );
        assert_eq!(
            JarvisLink::parse("jarvis://bot"),
            Err(JarvisLinkError::MissingTarget)
        );
        assert_eq!(
            JarvisLink::parse("jarvis://space"),
            Err(JarvisLinkError::MissingTarget)
        );
        assert_eq!(
            JarvisLink::parse("jarvis://unknown/123"),
            Err(JarvisLinkError::UnknownKind("unknown".to_string()))
        );
        assert_eq!(
            JarvisLink::parse("jarvis://issue/Jarvis/0"),
            Err(JarvisLinkError::InvalidIssueNumber("0".to_string()))
        );
        assert_eq!(
            JarvisLink::parse("jarvis://issue/Jarvis/-5"),
            Err(JarvisLinkError::InvalidIssueNumber("-5".to_string()))
        );
        assert_eq!(
            JarvisLink::parse("jarvis://issue/Jarvis/abc"),
            Err(JarvisLinkError::InvalidIssueNumber("abc".to_string()))
        );
        assert_eq!(
            JarvisLink::parse("jarvis://issue/Jarvis/1/extra"),
            Err(JarvisLinkError::ExtraPathSegments)
        );
        assert_eq!(
            JarvisLink::parse("jarvis://session/a/b"),
            Err(JarvisLinkError::ExtraPathSegments)
        );
        assert_eq!(
            JarvisLink::parse("jarvis://bot/a/b"),
            Err(JarvisLinkError::ExtraPathSegments)
        );
        assert_eq!(
            JarvisLink::parse("jarvis://space/a/b"),
            Err(JarvisLinkError::ExtraPathSegments)
        );
        assert_eq!(
            JarvisLink::parse("jarvis://issue//5"),
            Err(JarvisLinkError::MissingTarget)
        );

        // `try_parse` should return Some(Err(...)) for malformed jarvis:// links
        // so callers show a notice instead of handing them to the OS browser.
        assert!(matches!(
            JarvisLink::try_parse("jarvis://unknown/xyz"),
            Some(Err(JarvisLinkError::UnknownKind(_)))
        ));
    }
}
