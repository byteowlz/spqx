use crate::{
    error::require, model::Remembered, Asset, Clip, Error, Passage, Project, Result, Speaker, Take,
    Voice,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Replacing a take must explicitly preserve starts or ripple later clips.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Timing {
    Ripple,
    Preserve,
}
/// Completed take metadata, created only after an adapter/importer has retained and checked audio.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TakeInput {
    pub passage_id: String,
    pub voice_id: String,
    pub request_text: String,
    pub language: String,
    pub label: String,
    pub asset: Asset,
    pub producer: String,
}
/// Intended performance metadata supplied with completed audio; asset identity is derived, not trusted.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TakeMetadata {
    pub passage_id: String,
    pub voice_id: String,
    pub request_text: String,
    pub language: String,
    pub label: String,
    pub producer: String,
}
impl TakeMetadata {
    pub(crate) fn with_asset(self, asset: Asset) -> TakeInput {
        TakeInput {
            passage_id: self.passage_id,
            voice_id: self.voice_id,
            request_text: self.request_text,
            language: self.language,
            label: self.label,
            producer: self.producer,
            asset,
        }
    }
}
/// The deterministic command vocabulary shared by every presentation/agent adapter.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(tag = "type", rename_all_fields = "camelCase", deny_unknown_fields)]
pub enum Command {
    #[serde(rename = "title")]
    Title { value: String },
    #[serde(rename = "voice.add")]
    VoiceAdd {
        name: String,
        binding: String,
        brief: String,
    },
    #[serde(rename = "voice.assign")]
    VoiceAssign {
        speaker_id: String,
        voice_id: String,
    },
    #[serde(rename = "speaker.add")]
    SpeakerAdd { name: String, color: String },
    #[serde(rename = "speaker")]
    Speaker { id: String, speaker_id: String },
    #[serde(rename = "text")]
    Text { id: String, value: String },
    #[serde(rename = "passage.add")]
    PassageAdd { text: String, speaker_id: String },
    #[serde(rename = "script.import")]
    ScriptImport { text: String },
    #[serde(rename = "take.attach")]
    TakeAttach { take: TakeInput },
    #[serde(rename = "clip.add")]
    ClipAdd {
        passage_id: String,
        take_id: String,
        #[serde(default)]
        start: Option<f64>,
    },
    #[serde(rename = "clip.move")]
    ClipMove { id: String, start: f64 },
    #[serde(rename = "clip.trim")]
    ClipTrim { id: String, r#in: f64, out: f64 },
    #[serde(rename = "clip.timing")]
    ClipTiming {
        id: String,
        start: f64,
        r#in: f64,
        out: f64,
    },
    #[serde(rename = "clip.split")]
    ClipSplit { id: String, at: f64 },
    #[serde(rename = "clip.remove")]
    ClipRemove { id: String },
    #[serde(rename = "clip.speaker")]
    ClipSpeaker {
        id: String,
        speaker_id: String,
        #[serde(default)]
        start: Option<f64>,
    },
    #[serde(rename = "take.replace")]
    TakeReplace {
        clip_id: String,
        take_id: String,
        mode: Timing,
    },
}
impl Project {
    /// Validate and plan a command without touching the input or any storage/model.
    pub fn apply(&self, op: &Command) -> Result<Self> {
        self.validate()?;
        let mut next = self.clone();
        next.edit(op)?;
        next.revision += 1;
        next.validate()?;
        Ok(next)
    }
    fn edit(&mut self, op: &Command) -> Result<()> {
        match op {
            Command::Title { value } => self.title = value.clone(),
            Command::VoiceAdd {
                name,
                binding,
                brief,
            } => {
                let id = self.next('v')?;
                self.voices.push(Voice {
                    id,
                    name: name.clone(),
                    binding: binding.clone(),
                    brief: brief.clone(),
                });
            }
            Command::VoiceAssign {
                speaker_id,
                voice_id,
            } => {
                self.voice(voice_id)?;
                self.speaker_mut(speaker_id)?.voice_id = Some(voice_id.clone());
            }
            Command::SpeakerAdd { name, color } => {
                let id = self.next('s')?;
                self.speakers.push(Speaker {
                    id,
                    name: name.clone(),
                    color: color.clone(),
                    voice_id: None,
                });
            }
            Command::Speaker { id, speaker_id } => {
                self.speaker(speaker_id)?;
                self.passage_mut(id)?.speaker_id = speaker_id.clone();
            }
            Command::Text { id, value } => self.passage_mut(id)?.text = value.clone(),
            Command::PassageAdd { text, speaker_id } => self.add_passage(text, speaker_id)?,
            Command::ScriptImport { text } => self.import_script(text)?,
            Command::TakeAttach { take } => self.attach(take)?,
            Command::ClipAdd {
                passage_id,
                take_id,
                start,
            } => {
                let take = self.take(take_id)?.clone();
                require(take.passage_id == *passage_id, "Clip/take passage mismatch")?;
                let at = start.unwrap_or_else(|| {
                    if self.clips.is_empty() {
                        0.0
                    } else {
                        self.duration() + 0.4
                    }
                });
                let id = self.next('c')?;
                self.clips.push(Clip {
                    id,
                    passage_id: passage_id.clone(),
                    take_id: take_id.clone(),
                    start: at,
                    r#in: 0.0,
                    out: take.duration(),
                    speaker_id: None,
                    remembered: vec![],
                });
            }
            Command::ClipMove { id, start } => self.clip_mut(id)?.start = *start,
            Command::ClipTrim { id, r#in, out } => {
                let c = self.clip_mut(id)?;
                c.r#in = *r#in;
                c.out = *out;
            }
            Command::ClipTiming {
                id,
                start,
                r#in,
                out,
            } => {
                let c = self.clip_mut(id)?;
                c.start = *start;
                c.r#in = *r#in;
                c.out = *out;
            }
            Command::ClipSplit { id, at } => self.split(id, *at)?,
            Command::ClipRemove { id } => {
                self.clip(id)?;
                self.clips.retain(|c| c.id != *id);
            }
            Command::ClipSpeaker {
                id,
                speaker_id,
                start,
            } => self.move_speaker(id, speaker_id, *start)?,
            Command::TakeReplace {
                clip_id,
                take_id,
                mode,
            } => self.replace(clip_id, take_id, *mode)?,
        }
        Ok(())
    }
    fn add_passage(&mut self, text: &str, speaker_id: &str) -> Result<()> {
        self.speaker(speaker_id)?;
        let id = self.next('p')?;
        self.passages.push(Passage {
            id,
            speaker_id: speaker_id.into(),
            text: text.into(),
        });
        Ok(())
    }
    fn attach(&mut self, t: &TakeInput) -> Result<()> {
        let id = self.next('t')?;
        self.takes.push(Take {
            id,
            passage_id: t.passage_id.clone(),
            voice_id: t.voice_id.clone(),
            request_text: t.request_text.clone(),
            language: t.language.clone(),
            label: t.label.clone(),
            asset: t.asset.clone(),
            producer: t.producer.clone(),
        });
        Ok(())
    }
    fn import_script(&mut self, text: &str) -> Result<()> {
        require(
            text.chars().count() <= 50_000,
            "Import exceeds50,000 characters",
        )?;
        let lines: Vec<_> = text
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        require(
            !lines.is_empty() && lines.len() <= 100,
            "Import1..100 passages",
        )?;
        for line in lines {
            let parsed = line.split_once(':').and_then(|(name, text)| {
                self.speakers
                    .iter()
                    .find(|s| s.name.eq_ignore_ascii_case(name.trim()))
                    .map(|s| (s.id.clone(), text.trim()))
            });
            let (speaker, text) = parsed.unwrap_or_else(|| (self.speakers[0].id.clone(), line));
            self.add_passage(text, &speaker)?;
        }
        Ok(())
    }
    fn split(&mut self, id: &str, at: f64) -> Result<()> {
        let c = self.clip(id)?.clone();
        let offset = at - c.start;
        require(
            at.is_finite() && offset >= 0.1 && offset <= c.duration() - 0.1,
            "Split must be at least0.1second from either edge",
        )?;
        let mut right = c.clone();
        right.id = self.next('c')?;
        right.start = at;
        right.r#in = c.r#in + offset;
        self.clip_mut(id)?.out = right.r#in;
        self.clips.push(right);
        Ok(())
    }
    fn replace(&mut self, id: &str, take_id: &str, mode: Timing) -> Result<()> {
        let c = self.clip(id)?.clone();
        let t = self.take(take_id)?.clone();
        require(
            t.passage_id == c.passage_id,
            "Take belongs to another passage",
        )?;
        let duration = t.duration();
        let delta = duration - c.duration();
        let clip = self.clip_mut(id)?;
        clip.take_id = t.id;
        clip.r#in = 0.0;
        clip.out = duration;
        if mode == Timing::Ripple {
            for other in &mut self.clips {
                if other.id != id && other.start >= c.end() - 0.001 {
                    other.start = (other.start + delta).max(0.0);
                }
            }
        }
        Ok(())
    }
    fn move_speaker(&mut self, id: &str, speaker_id: &str, start: Option<f64>) -> Result<()> {
        let c = self.clip(id)?.clone();
        let p = self.passage(&c.passage_id)?;
        let role = self.speaker(speaker_id)?;
        let voice = role
            .voice_id
            .as_deref()
            .ok_or_else(|| Error::new("VOICE_REQUIRED", "Assign a voice before moving a clip"))?;
        let candidates: Vec<_> = self
            .takes
            .iter()
            .filter(|t| t.passage_id == p.id && t.voice_id == voice && t.request_text == p.text)
            .collect();
        let saved = c
            .remembered
            .iter()
            .find(|r| candidates.iter().any(|t| t.id == r.take_id))
            .cloned();
        let take = if let Some(r) = &saved {
            self.take(&r.take_id)?
        } else {
            candidates.first().copied().ok_or_else(|| {
                Error::new(
                    "TAKE_REQUIRED",
                    "Generate/select a compatible take before changing this placement's cast",
                )
            })?
        };
        let take_id = take.id.clone();
        let out = take.duration();
        let current = self.take(&c.take_id)?.clone();
        let retained: Vec<_> = c
            .remembered
            .iter()
            .filter(|r| {
                self.take(&r.take_id).is_ok_and(|t| {
                    t.voice_id != current.voice_id || t.request_text != current.request_text
                })
            })
            .cloned()
            .collect();
        let clip = self.clip_mut(id)?;
        clip.remembered = retained;
        clip.remembered.push(Remembered {
            take_id: c.take_id,
            r#in: c.r#in,
            out: c.out,
        });
        clip.take_id = take_id;
        clip.speaker_id = Some(speaker_id.into());
        clip.r#in = saved.as_ref().map_or(0.0, |r| r.r#in);
        clip.out = saved.map_or(out, |r| r.out);
        if let Some(at) = start {
            clip.start = at;
        }
        Ok(())
    }
    fn speaker_mut(&mut self, id: &str) -> Result<&mut Speaker> {
        self.speakers
            .iter_mut()
            .find(|x| x.id == id)
            .ok_or_else(|| Error::new("UNKNOWN_ID", format!("Unknown speaker:{id}")))
    }
    fn passage_mut(&mut self, id: &str) -> Result<&mut Passage> {
        self.passages
            .iter_mut()
            .find(|x| x.id == id)
            .ok_or_else(|| Error::new("UNKNOWN_ID", format!("Unknown passage:{id}")))
    }
    fn clip_mut(&mut self, id: &str) -> Result<&mut Clip> {
        self.clips
            .iter_mut()
            .find(|x| x.id == id)
            .ok_or_else(|| Error::new("UNKNOWN_ID", format!("Unknown clip:{id}")))
    }
}
