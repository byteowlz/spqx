use super::*;
use anyhow::{bail, Context};
use serde::Deserialize;

pub(super) const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Speak {
    pub version: u32,
    pub text: String,
    #[serde(default)]
    pub voice: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
}
impl Speak {
    pub fn parse(kind: u8, payload: &[u8]) -> Result<Self> {
        let mut request = if kind == WORKER_INPUT_SPEAK {
            Self {
                version: 1,
                text: std::str::from_utf8(payload)?.into(),
                voice: None,
                language: None,
            }
        } else {
            let value: Self = serde_json::from_slice(payload).context("invalid speak-v2 JSON")?;
            if value.version != 2 {
                bail!("unsupported speak version (expected 2)");
            }
            value
        };
        if request.version == 2 && request.text.len() > 16384 {
            bail!("speak-v2 text exceeds 16 KiB");
        }
        request.text = request.text.trim().into();
        if request.text.is_empty() || request.text.contains('\0') {
            bail!("text must be nonempty UTF-8 without NUL");
        }
        if let Some(language) = &request.language {
            let normalized = normalize_language(language);
            if language.trim().is_empty()
                || ![
                    "auto",
                    "english",
                    "german",
                    "french",
                    "spanish",
                    "italian",
                    "portuguese",
                    "japanese",
                    "korean",
                    "chinese",
                    "russian",
                ]
                .contains(&normalized.as_str())
            {
                bail!("unsupported request language");
            }
            request.language = Some(normalized);
        }
        Ok(request)
    }
}

#[derive(Debug)]
pub(super) struct Frame {
    pub frame_type: u8,
    pub request_id: u32,
    pub payload: Vec<u8>,
}
pub(super) fn read_frame<R: Read>(reader: &mut R) -> Result<Option<Frame>> {
    let mut header = [0u8; FRAME_HEADER_BYTES];
    let count = reader.read(&mut header[..1])?;
    if count == 0 {
        return Ok(None);
    }
    reader
        .read_exact(&mut header[1..])
        .context("truncated frame header")?;
    let frame_type = header[0];
    let request_id = u32::from_le_bytes(header[1..5].try_into()?);
    let length = u32::from_le_bytes(header[5..9].try_into()?) as usize;
    if length > MAX_FRAME_BYTES {
        bail!("worker frame exceeds 4 MiB");
    }
    if matches!(
        frame_type,
        WORKER_INPUT_CANCEL | WORKER_INPUT_SHUTDOWN | WORKER_INPUT_CAPABILITIES
    ) && length != 0
    {
        bail!("control frame payload must be empty");
    }
    let mut payload = vec![0; length];
    reader
        .read_exact(&mut payload)
        .context("truncated frame payload")?;
    Ok(Some(Frame {
        frame_type,
        request_id,
        payload,
    }))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn versioned_requests_are_strict_and_language_is_normalized() {
        let r = Speak::parse(
            4,
            br#"{"version":2,"text":" Hallo ","voice":"tommy","language":"de-DE"}"#,
        )
        .unwrap();
        assert_eq!(
            (r.text, r.language),
            ("Hallo".into(), Some("german".into()))
        );
        for bad in [
            r#"{"version":1,"text":"hi"}"#,
            r#"{"version":2,"text":"hi","seed":1}"#,
            r#"{"version":2,"text":"hi","language":"typo"}"#,
            r#"{"version":2,"text":" "}"#,
        ] {
            assert!(Speak::parse(4, bad.as_bytes()).is_err());
        }
        assert!(Speak::parse(
            4,
            &serde_json::to_vec(&serde_json::json!({"version":2,"text":"a".repeat(16385)}))
                .unwrap()
        )
        .is_err());
        assert!(Speak::parse(
            4,
            r#"{"version":2,"text":"hi","language":"日本語"}"#.as_bytes()
        )
        .is_err());
        let old = Speak::parse(1, b"hello").unwrap();
        assert!(old.voice.is_none());
        assert_eq!(old.version, 1);
    }
    #[test]
    fn eof_truncation_and_bounds_are_distinct() {
        assert!(read_frame(&mut &b""[..]).unwrap().is_none());
        assert!(read_frame(&mut &b"\x01\x00"[..]).is_err());
        let mut header = vec![1];
        header.extend_from_slice(&1u32.to_le_bytes());
        header.extend_from_slice(&((MAX_FRAME_BYTES + 1) as u32).to_le_bytes());
        assert!(read_frame(&mut header.as_slice())
            .unwrap_err()
            .to_string()
            .contains("4 MiB"));
        header[5..9].copy_from_slice(&4u32.to_le_bytes());
        assert!(read_frame(&mut header.as_slice()).is_err());
    }
}
