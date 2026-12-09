//! A bounded conditioning cache; entries share the factory's one loaded model.
use anyhow::{bail, Context, Result};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    rc::Rc,
};

/// Legacy reference registry for per-request names; never written by the worker.
#[derive(Debug, Clone)]
pub struct VoiceRegistry {
    /// Root containing <name>/reference.wav and reference.txt.
    pub directory: PathBuf,
    /// Additional prepared voice/language entries, excluding the pinned startup voice.
    pub capacity: usize,
}
#[derive(Clone)]
pub(super) struct Reference {
    pub wav: PathBuf,
    pub text: String,
    transcript: Option<PathBuf>,
    audio_hash: String,
}
impl Reference {
    pub fn snapshot(wav: PathBuf, text: String) -> Result<Self> {
        if text.trim().is_empty() || text.contains('\0') {
            bail!("invalid reference transcript");
        }
        if !std::fs::metadata(&wav)?.is_file() {
            bail!("reference audio must be a regular file");
        }
        let audio_hash = crate::conditioning::hash_file(&wav)?;
        Ok(Self {
            wav,
            text,
            transcript: None,
            audio_hash,
        })
    }
    fn named(root: &Path, name: &str) -> Result<Self> {
        if name.is_empty()
            || name.len() > 128
            || name == "."
            || name == ".."
            || name
                .chars()
                .any(|c| c.is_control() || c == '/' || c == '\\' || c == ':')
        {
            bail!("invalid registry voice name (expected one registry component)");
        }
        let dir = root.join(name);
        let transcript = dir.join("reference.txt");
        let text = read_text(&transcript).context("registry voice transcript unavailable")?;
        let mut reference = Self::snapshot(dir.join("reference.wav"), text)
            .context("registry voice unavailable")?;
        reference.transcript = Some(transcript);
        Ok(reference)
    }
    pub fn unchanged(&self) -> Result<()> {
        if crate::conditioning::hash_file(&self.wav)? != self.audio_hash {
            bail!("reference changed while preparing");
        }
        if let Some(path) = &self.transcript {
            if read_text(path)? != self.text {
                bail!("transcript changed while preparing");
            }
        }
        Ok(())
    }
    fn key(&self, language: &str) -> Key {
        Key {
            audio: self.audio_hash.clone(),
            text: crate::conditioning::hash_bytes(self.text.as_bytes()),
            language: language.into(),
        }
    }
}
fn read_text(path: &Path) -> Result<String> {
    Ok(crate::stdio::read_text_file(path, 65536)?.trim().to_owned())
}
#[derive(Clone, PartialEq, Eq)]
struct Key {
    audio: String,
    text: String,
    language: String,
}
impl Key {
    fn same_source(&self, other: &Self) -> bool {
        self.audio == other.audio && self.text == other.text
    }
}
pub(super) struct Selected<T> {
    pub session: Rc<T>,
    pub cache_hit: bool,
    pub voice_changed: bool,
}
pub(super) struct VoiceBank<T> {
    default: Rc<T>,
    reference: Reference,
    default_key: Key,
    last: Key,
    registry: Option<VoiceRegistry>,
    entries: VecDeque<(Key, Rc<T>)>,
}
impl<T> VoiceBank<T> {
    pub fn new(
        default: T,
        reference: Reference,
        language: &str,
        registry: Option<VoiceRegistry>,
    ) -> Result<Self> {
        if registry.as_ref().is_some_and(|r| r.capacity > 64) {
            bail!("voice cache capacity exceeds 64");
        }
        reference.unchanged()?;
        let key = reference.key(language);
        Ok(Self {
            default: Rc::new(default),
            reference,
            default_key: key.clone(),
            last: key,
            registry,
            entries: VecDeque::new(),
        })
    }
    pub fn base(&self) -> &T {
        &self.default
    }
    pub fn capacity(&self) -> usize {
        self.registry.as_ref().map_or(0, |r| r.capacity)
    }
    pub fn has_registry(&self) -> bool {
        self.registry.is_some()
    }
    pub fn legacy(&mut self) -> Selected<T> {
        let changed = self.last != self.default_key;
        self.last = self.default_key.clone();
        Selected {
            session: Rc::clone(&self.default),
            cache_hit: true,
            voice_changed: changed,
        }
    }
    pub fn select(
        &mut self,
        name: Option<&str>,
        language: Option<&str>,
        supported: bool,
        prepare: impl FnOnce(&T, &Reference, &str, bool) -> Result<T>,
    ) -> Result<Selected<T>> {
        if name.is_none() && language.is_none() {
            return Ok(self.legacy());
        }
        if !supported {
            bail!("per-request voice/language is unavailable for this engine; no model-per-voice fallback");
        }
        let reference = if let Some(name) = name {
            Reference::named(
                &self
                    .registry
                    .as_ref()
                    .context("worker has no voice registry")?
                    .directory,
                name,
            )?
        } else {
            self.reference.clone()
        };
        let language = language.unwrap_or(&self.default_key.language);
        let key = reference.key(language);
        let changed = self.last != key;
        if key == self.default_key {
            reference.unchanged()?;
            self.last = key;
            return Ok(Selected {
                session: Rc::clone(&self.default),
                cache_hit: true,
                voice_changed: changed,
            });
        }
        if let Some(index) = self.entries.iter().position(|(k, _)| k == &key) {
            let entry = self
                .entries
                .remove(index)
                .context("voice cache entry disappeared")?;
            reference.unchanged()?;
            let session = Rc::clone(&entry.1);
            self.entries.push_back(entry);
            self.last = key;
            return Ok(Selected {
                session,
                cache_hit: true,
                voice_changed: changed,
            });
        }
        let source = if key.same_source(&self.default_key) {
            Some(Rc::clone(&self.default))
        } else {
            self.entries
                .iter()
                .find(|(k, _)| k.same_source(&key))
                .map(|(_, s)| Rc::clone(s))
        };
        let capacity = self.capacity();
        if self.entries.len() >= capacity {
            self.entries.pop_front();
        }
        let session = Rc::new(prepare(
            source.as_deref().unwrap_or(&self.default),
            &reference,
            language,
            source.is_some(),
        )?);
        reference.unchanged()?;
        if capacity > 0 {
            self.entries.push_back((key.clone(), Rc::clone(&session)));
        }
        self.last = key;
        Ok(Selected {
            session,
            cache_hit: false,
            voice_changed: changed,
        })
    }
}

#[cfg(test)]
mod tests;
