use std::fmt;
use std::str::FromStr;

/// Canonical URI scheme for in-app Ti Agent deep links.
pub const TI_LINK_SCHEME: &str = "ti";

/// Reference to an issue inside a `ti://issue/...` deep link.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum IssueRef {
    /// Direct issue identifier (full UUID or unambiguous prefix).
    Id(String),
    /// Per-space sequential issue number (`ti://issue/<space_id_or_name>/<number>`).
    SpaceNumber { space: String, number: i64 },
}

/// Strongly typed canonical `ti://` in-app deep link.
///
/// Supported canonical forms:
/// - `ti://issue/<uuid>`
/// - `ti://issue/<space_id_or_name>/<number>`
/// - `ti://session/<session_id>`
/// - `ti://bot/<bot_id>`
/// - `ti://space/<space_id>`
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TiLink {
    Issue(IssueRef),
    Session(String),
    Bot(String),
    Space(String),
}

/// Error returned when parsing a `ti://` deep link fails.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TiLinkError {
    #[error("not a ti:// link")]
    NotTiScheme,
    #[error("missing target in ti:// link")]
    MissingTarget,
    #[error("unsupported ti:// link type '{0}'")]
    UnknownKind(String),
    #[error("invalid issue number '{0}' (expected a positive integer)")]
    InvalidIssueNumber(String),
    #[error("unexpected extra path segments in ti:// link")]
    ExtraPathSegments,
}

impl TiLink {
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

    /// Returns `true` if `raw` starts with the `ti://` scheme (case-insensitive).
    ///
    /// External URLs (`https://`, `http://`, `mailto:`, etc.) return `false` so callers
    /// can pass them straight through to the OS browser.
    pub fn is_ti_uri(raw: &str) -> bool {
        let trimmed = raw.trim();
        trimmed
            .get(..TI_LINK_SCHEME.len() + 3)
            .map(|prefix| prefix.eq_ignore_ascii_case("ti://"))
            .unwrap_or(false)
    }

    /// Attempts to parse `raw` as a `ti://` deep link, returning `None` for
    /// non-`ti://` URLs (so external links pass through cleanly).
    pub fn try_parse(raw: &str) -> Option<Result<Self, TiLinkError>> {
        if !Self::is_ti_uri(raw) {
            return None;
        }
        Some(Self::parse(raw))
    }

    /// Parses a `ti://` deep link URI into a strongly typed [`TiLink`].
    pub fn parse(raw: &str) -> Result<Self, TiLinkError> {
        let trimmed = raw.trim();
        if !Self::is_ti_uri(trimmed) {
            return Err(TiLinkError::NotTiScheme);
        }

        let rest = &trimmed[TI_LINK_SCHEME.len() + 3..];
        // Strip optional query string and fragment.
        let path_part = rest.split(['?', '#']).next().unwrap_or("");
        // Strip trailing slashes only (preserve internal empty segments as invalid).
        let path_part = path_part.trim_end_matches('/');
        if path_part.is_empty() {
            return Err(TiLinkError::MissingTarget);
        }

        let segments: Vec<&str> = path_part.split('/').collect();
        let kind = segments[0].to_ascii_lowercase();
        let args = &segments[1..];

        match kind.as_str() {
            "issue" => match args {
                [] => Err(TiLinkError::MissingTarget),
                [id_raw] => {
                    let id = percent_decode(id_raw).trim().to_string();
                    if id.is_empty() {
                        return Err(TiLinkError::MissingTarget);
                    }
                    Ok(Self::Issue(IssueRef::Id(id)))
                }
                [space_raw, num_raw] => {
                    let space = percent_decode(space_raw).trim().to_string();
                    if space.is_empty() {
                        return Err(TiLinkError::MissingTarget);
                    }
                    let num_decoded = percent_decode(num_raw);
                    let num_str = num_decoded.trim();
                    let num_str = num_str.strip_prefix('#').unwrap_or(num_str);
                    let number = num_str
                        .parse::<i64>()
                        .map_err(|_| TiLinkError::InvalidIssueNumber(num_decoded.clone()))?;
                    if number <= 0 {
                        return Err(TiLinkError::InvalidIssueNumber(num_decoded));
                    }
                    Ok(Self::Issue(IssueRef::SpaceNumber { space, number }))
                }
                _ => Err(TiLinkError::ExtraPathSegments),
            },
            "session" => match args {
                [] => Err(TiLinkError::MissingTarget),
                [id_raw] => {
                    let id = percent_decode(id_raw).trim().to_string();
                    if id.is_empty() {
                        return Err(TiLinkError::MissingTarget);
                    }
                    Ok(Self::Session(id))
                }
                _ => Err(TiLinkError::ExtraPathSegments),
            },
            "bot" => match args {
                [] => Err(TiLinkError::MissingTarget),
                [id_raw] => {
                    let id = percent_decode(id_raw).trim().to_string();
                    if id.is_empty() {
                        return Err(TiLinkError::MissingTarget);
                    }
                    Ok(Self::Bot(id))
                }
                _ => Err(TiLinkError::ExtraPathSegments),
            },
            "space" => match args {
                [] => Err(TiLinkError::MissingTarget),
                [id_raw] => {
                    let id = percent_decode(id_raw).trim().to_string();
                    if id.is_empty() {
                        return Err(TiLinkError::MissingTarget);
                    }
                    Ok(Self::Space(id))
                }
                _ => Err(TiLinkError::ExtraPathSegments),
            },
            other => Err(TiLinkError::UnknownKind(other.to_string())),
        }
    }

    /// Formats this deep link into its canonical `ti://...` URI string.
    pub fn to_uri(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for TiLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Issue(IssueRef::Id(id)) => {
                write!(f, "{TI_LINK_SCHEME}://issue/{}", percent_encode_segment(id))
            }
            Self::Issue(IssueRef::SpaceNumber { space, number }) => {
                write!(
                    f,
                    "{TI_LINK_SCHEME}://issue/{}/{}",
                    percent_encode_segment(space),
                    number
                )
            }
            Self::Session(id) => {
                write!(f, "{TI_LINK_SCHEME}://session/{}", percent_encode_segment(id))
            }
            Self::Bot(id) => {
                write!(f, "{TI_LINK_SCHEME}://bot/{}", percent_encode_segment(id))
            }
            Self::Space(id) => {
                write!(f, "{TI_LINK_SCHEME}://space/{}", percent_encode_segment(id))
            }
        }
    }
}

impl FromStr for TiLink {
    type Err = TiLinkError;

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
        let uri = "ti://issue/7e98922e-1111-2222-3333-444455556666";
        let link = TiLink::parse(uri).expect("should parse issue uuid");
        assert_eq!(
            link,
            TiLink::Issue(IssueRef::Id(
                "7e98922e-1111-2222-3333-444455556666".to_string()
            ))
        );
        assert_eq!(link.to_uri(), uri);
    }

    #[test]
    fn parse_and_format_issue_by_space_and_number() {
        let uri = "ti://issue/Ti/42";
        let link = TiLink::parse(uri).expect("should parse issue space/number");
        assert_eq!(
            link,
            TiLink::Issue(IssueRef::SpaceNumber {
                space: "Ti".to_string(),
                number: 42,
            })
        );
        assert_eq!(link.to_uri(), uri);
    }

    #[test]
    fn parse_and_format_issue_with_percent_encoded_space_name() {
        let link = TiLink::issue_number("My Workspace", 7);
        assert_eq!(link.to_uri(), "ti://issue/My%20Workspace/7");
        let parsed = TiLink::parse(&link.to_uri()).expect("round-trip should parse");
        assert_eq!(parsed, link);

        // Also accept percent-encoded leading `#` on issue number.
        let parsed_hash =
            TiLink::parse("ti://issue/My%20Workspace/%237").expect("should strip #");
        assert_eq!(parsed_hash, link);
    }

    #[test]
    fn parse_and_format_session_bot_space() {
        let sess = TiLink::parse("ti://session/sess-123").unwrap();
        assert_eq!(sess, TiLink::Session("sess-123".to_string()));
        assert_eq!(sess.to_uri(), "ti://session/sess-123");

        let bot = TiLink::parse("ti://bot/bot-abc").unwrap();
        assert_eq!(bot, TiLink::Bot("bot-abc".to_string()));
        assert_eq!(bot.to_uri(), "ti://bot/bot-abc");

        let space = TiLink::parse("ti://space/sp-999").unwrap();
        assert_eq!(space, TiLink::Space("sp-999".to_string()));
        assert_eq!(space.to_uri(), "ti://space/sp-999");
    }

    #[test]
    fn case_insensitive_scheme_and_kind_and_trailing_slash() {
        let link = TiLink::parse("  TI://Issue/Ti/3/  ").unwrap();
        assert_eq!(link, TiLink::issue_number("Ti", 3));

        let sess = TiLink::parse("Ti://SESSION/abc?ref=1#top").unwrap();
        assert_eq!(sess, TiLink::session("abc"));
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
            assert!(!TiLink::is_ti_uri(url), "should not match: {url}");
            assert!(
                TiLink::try_parse(url).is_none(),
                "try_parse should return None for external URL: {url}"
            );
            assert_eq!(
                TiLink::parse(url),
                Err(TiLinkError::NotTiScheme),
                "parse should return NotTiScheme for: {url}"
            );
        }
    }

    #[test]
    fn invalid_ti_uris_return_typed_errors() {
        assert_eq!(
            TiLink::parse("ti://"),
            Err(TiLinkError::MissingTarget)
        );
        assert_eq!(
            TiLink::parse("ti://issue"),
            Err(TiLinkError::MissingTarget)
        );
        assert_eq!(
            TiLink::parse("ti://issue/"),
            Err(TiLinkError::MissingTarget)
        );
        assert_eq!(
            TiLink::parse("ti://session/"),
            Err(TiLinkError::MissingTarget)
        );
        assert_eq!(
            TiLink::parse("ti://bot"),
            Err(TiLinkError::MissingTarget)
        );
        assert_eq!(
            TiLink::parse("ti://space"),
            Err(TiLinkError::MissingTarget)
        );
        assert_eq!(
            TiLink::parse("ti://unknown/123"),
            Err(TiLinkError::UnknownKind("unknown".to_string()))
        );
        assert_eq!(
            TiLink::parse("ti://issue/Ti/0"),
            Err(TiLinkError::InvalidIssueNumber("0".to_string()))
        );
        assert_eq!(
            TiLink::parse("ti://issue/Ti/-5"),
            Err(TiLinkError::InvalidIssueNumber("-5".to_string()))
        );
        assert_eq!(
            TiLink::parse("ti://issue/Ti/abc"),
            Err(TiLinkError::InvalidIssueNumber("abc".to_string()))
        );
        assert_eq!(
            TiLink::parse("ti://issue/Ti/1/extra"),
            Err(TiLinkError::ExtraPathSegments)
        );
        assert_eq!(
            TiLink::parse("ti://session/a/b"),
            Err(TiLinkError::ExtraPathSegments)
        );
        assert_eq!(
            TiLink::parse("ti://bot/a/b"),
            Err(TiLinkError::ExtraPathSegments)
        );
        assert_eq!(
            TiLink::parse("ti://space/a/b"),
            Err(TiLinkError::ExtraPathSegments)
        );
        assert_eq!(
            TiLink::parse("ti://issue//5"),
            Err(TiLinkError::MissingTarget)
        );

        // `try_parse` should return Some(Err(...)) for malformed ti:// links
        // so callers show a notice instead of handing them to the OS browser.
        assert!(matches!(
            TiLink::try_parse("ti://unknown/xyz"),
            Some(Err(TiLinkError::UnknownKind(_)))
        ));
    }
}
