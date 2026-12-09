use crate::{error::require, Error, Result};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Real take assets are mono24kHz PCM16 WAV. Original references are not project take assets.
pub const RATE: u32 = 24_000;
pub(crate) const MAX_SECONDS: f64 = 600.0;
const SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// A project-local voice selection. Binding is an opaque engine-adapter identity, never a path.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Voice {
    pub id: String,
    pub name: String,
    pub binding: String,
    pub brief: String,
}
/// A cast role; unassigned roles are useful before a voice has been chosen.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Speaker {
    pub id: String,
    pub name: String,
    pub voice_id: Option<String>,
    pub color: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Passage {
    pub id: String,
    pub speaker_id: String,
    pub text: String,
}
/// Content identity and exact sample count of a completed, immutable take asset.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Asset {
    pub sha256: String,
    pub frames: u64,
    pub sample_rate: u32,
}
/// A kept performance. Text/cast edits never mutate or regenerate this result.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Take {
    pub id: String,
    pub passage_id: String,
    pub voice_id: String,
    pub request_text: String,
    pub language: String,
    pub label: String,
    pub asset: Asset,
    /// Producer/engine identity or explicit import provenance; not an authenticity claim.
    pub producer: String,
}
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Remembered {
    pub take_id: String,
    pub r#in: f64,
    pub out: f64,
}
/// Source interval placed on a cast track. Speaker overrides do not alter another placement.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Clip {
    pub id: String,
    pub passage_id: String,
    pub take_id: String,
    pub start: f64,
    pub r#in: f64,
    pub out: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub speaker_id: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remembered: Vec<Remembered>,
}
/// Actual shared timeline overlap, not a UI-only collision estimate.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Overlap {
    pub a: String,
    pub b: String,
    pub seconds: f64,
}
impl Clip {
    pub fn duration(&self) -> f64 {
        self.out - self.r#in
    }
    pub fn end(&self) -> f64 {
        self.start + self.duration()
    }
}
impl Take {
    pub fn duration(&self) -> f64 {
        self.asset.frames as f64 / f64::from(self.asset.sample_rate)
    }
}
/// Version2 is real-audio state. Version1 fixture sample IDs are deliberately not reinterpreted.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Project {
    pub version: u32,
    pub title: String,
    pub revision: u64,
    pub next_id: u64,
    pub voices: Vec<Voice>,
    pub speakers: Vec<Speaker>,
    pub passages: Vec<Passage>,
    pub takes: Vec<Take>,
    pub clips: Vec<Clip>,
}
impl Project {
    pub fn new(title: String) -> Result<Self> {
        let project = Self {
            version: 2,
            title,
            revision: 1,
            next_id: 100,
            voices: vec![],
            speakers: vec![
                Speaker {
                    id: "narrator".into(),
                    name: "Narrator".into(),
                    voice_id: None,
                    color: "amber".into(),
                },
                Speaker {
                    id: "mara".into(),
                    name: "Mara".into(),
                    voice_id: None,
                    color: "blue".into(),
                },
            ],
            passages: vec![],
            takes: vec![],
            clips: vec![],
        };
        project.validate()?;
        Ok(project)
    }
    pub fn voice(&self, id: &str) -> Result<&Voice> {
        find(&self.voices, id, |x| &x.id)
    }
    pub fn speaker(&self, id: &str) -> Result<&Speaker> {
        find(&self.speakers, id, |x| &x.id)
    }
    pub fn passage(&self, id: &str) -> Result<&Passage> {
        find(&self.passages, id, |x| &x.id)
    }
    pub fn take(&self, id: &str) -> Result<&Take> {
        find(&self.takes, id, |x| &x.id)
    }
    pub fn clip(&self, id: &str) -> Result<&Clip> {
        find(&self.clips, id, |x| &x.id)
    }
    pub fn speaker_for(&self, c: &Clip) -> Result<&Speaker> {
        self.speaker(
            c.speaker_id
                .as_deref()
                .unwrap_or(&self.passage(&c.passage_id)?.speaker_id),
        )
    }
    pub fn stale(&self, c: &Clip) -> Result<bool> {
        let take = self.take(&c.take_id)?;
        Ok(take.request_text != self.passage(&c.passage_id)?.text
            || self.speaker_for(c)?.voice_id.as_deref() != Some(take.voice_id.as_str()))
    }
    pub fn duration(&self) -> f64 {
        self.clips.iter().map(Clip::end).fold(0.0, f64::max)
    }
    pub fn overlaps(&self) -> Vec<Overlap> {
        let mut pairs = vec![];
        for (i, a) in self.clips.iter().enumerate() {
            for b in &self.clips[i + 1..] {
                let seconds = a.end().min(b.end()) - a.start.max(b.start);
                if seconds > 0.001 {
                    pairs.push(Overlap {
                        a: a.id.clone(),
                        b: b.id.clone(),
                        seconds,
                    });
                }
            }
        }
        pairs
    }
    pub(crate) fn next(&mut self, prefix: char) -> Result<String> {
        require(self.next_id < SAFE_INTEGER, "ID counter exhausted")?;
        let id = format!("{prefix}{}", self.next_id);
        self.next_id += 1;
        Ok(id)
    }
    pub fn validate(&self) -> Result<()> {
        if self.version != 2 {
            return Err(Error::new("UNSUPPORTED_VERSION","Expected real-audio project version2; sample-only prototype projects need explicit import"));
        }
        require(
            self.title.chars().count() <= 160,
            "Title exceeds160 characters",
        )?;
        require(
            (1..SAFE_INTEGER).contains(&self.revision) && (1..SAFE_INTEGER).contains(&self.next_id),
            "Invalid revision/ID counter",
        )?;
        self.validate_ids()?;
        require(
            !self.speakers.is_empty() && self.speakers.len() <= 32,
            "Expected1..32 cast roles",
        )?;
        for v in &self.voices {
            require(
                !v.name.trim().is_empty()
                    && v.name.chars().count() <= 80
                    && !v.binding.is_empty()
                    && v.binding.len() <= 256
                    && v.brief.len() <= 16_000,
                "Invalid voice",
            )?;
        }
        for s in &self.speakers {
            if let Some(id) = &s.voice_id {
                self.voice(id)?;
            }
            require(
                !s.name.trim().is_empty()
                    && s.name.chars().count() <= 80
                    && ["amber", "blue"].contains(&s.color.as_str()),
                "Invalid speaker",
            )?;
        }
        for p in &self.passages {
            self.speaker(&p.speaker_id)?;
            require(
                p.text.chars().count() <= 20_000,
                "Passage exceeds20,000 characters",
            )?;
        }
        for t in &self.takes {
            self.validate_take(t)?;
        }
        for c in &self.clips {
            self.validate_clip(c)?;
        }
        require(
            serde_json::to_vec(self)?.len() <= 2 * 1024 * 1024,
            "Project exceeds2MiB",
        )?;
        Ok(())
    }
    fn validate_ids(&self) -> Result<()> {
        let groups = [
            self.voices
                .iter()
                .map(|x| x.id.as_str())
                .collect::<Vec<_>>(),
            self.speakers.iter().map(|x| x.id.as_str()).collect(),
            self.passages.iter().map(|x| x.id.as_str()).collect(),
            self.takes.iter().map(|x| x.id.as_str()).collect(),
            self.clips.iter().map(|x| x.id.as_str()).collect(),
        ];
        let mut seen = HashSet::new();
        for group in groups {
            require(group.len() <= 512, "Collection exceeds512 entries")?;
            for id in group {
                require(valid_id(id) && seen.insert(id), "Duplicate/invalid ID")?;
            }
        }
        Ok(())
    }
    fn validate_take(&self, t: &Take) -> Result<()> {
        self.passage(&t.passage_id)?;
        self.voice(&t.voice_id)?;
        require(
            t.request_text.chars().count() <= 20_000
                && t.label.chars().count() <= 80
                && !t.language.is_empty()
                && t.language.len() <= 32
                && !t.producer.is_empty()
                && t.producer.len() <= 1024,
            "Invalid take metadata",
        )?;
        require(
            t.asset.sha256.len() == 64
                && t.asset
                    .sha256
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()),
            "Invalid asset hash",
        )?;
        require(
            t.asset.sample_rate == RATE
                && t.asset.frames >= 2400
                && t.asset.frames <= u64::from(RATE) * 600,
            "Take must be0.1..600seconds, mono24kPCM16",
        )
    }
    fn validate_clip(&self, c: &Clip) -> Result<()> {
        self.speaker_for(c)?;
        let take = self.take(&c.take_id)?;
        require(
            take.passage_id == c.passage_id,
            "Clip/take passage mismatch",
        )?;
        require(
            [c.start, c.r#in, c.out].iter().all(|x| x.is_finite())
                && c.start >= 0.0
                && c.end() <= MAX_SECONDS
                && c.r#in >= 0.0
                && c.out <= take.duration()
                && c.duration() >= 0.1,
            "Invalid clip interval",
        )?;
        require(c.remembered.len() <= 64, "Too many remembered selections")?;
        for r in &c.remembered {
            let t = self.take(&r.take_id)?;
            require(
                t.passage_id == c.passage_id
                    && r.r#in.is_finite()
                    && r.out.is_finite()
                    && r.r#in >= 0.0
                    && r.out <= t.duration()
                    && r.out - r.r#in >= 0.1,
                "Invalid remembered interval",
            )?;
        }
        Ok(())
    }
}
fn find<'a, T>(items: &'a [T], id: &str, key: impl Fn(&T) -> &String) -> Result<&'a T> {
    items
        .iter()
        .find(|x| key(x) == id)
        .ok_or_else(|| Error::new("UNKNOWN_ID", format!("Unknown ID: {id}")))
}
fn valid_id(s: &str) -> bool {
    matches!(s.as_bytes(), [b'a'..=b'z', rest @ ..]
        if rest.len() < 64 && rest.iter().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-')))
}
