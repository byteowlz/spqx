use crate::{error::require, Asset, Project, Result, RATE};
use std::io::Cursor;

/// A bounded deterministic arrangement export. No time-stretch or silent resampling.
#[derive(Debug)]
pub struct Export {
    pub wav: Vec<u8>,
    pub frames: u64,
    pub peak: f64,
    pub normalized: bool,
}
impl Export {
    /// Atomically write a NEW export. Never overwrite a project, reference, or existing output.
    pub fn write_new(&self, path: &std::path::Path) -> Result<()> {
        use std::io::Write;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        file.write_all(&self.wav)?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path)
            .map_err(|e| crate::Error::from(e.error))?;
        #[cfg(unix)]
        {
            std::fs::File::open(parent)?.sync_all()?;
        }
        Ok(())
    }
}
pub(crate) fn render(
    project: &Project,
    mut source: impl FnMut(&Asset) -> Result<Vec<i16>>,
) -> Result<Export> {
    project.validate()?;
    let seconds = project.duration();
    require(
        seconds > 0.0 && seconds <= 600.0,
        "Export needs a nonempty arrangement of at most10minutes",
    )?;
    let frame = |seconds: f64| (seconds * f64::from(RATE)).round() as usize;
    let frames = project
        .clips
        .iter()
        .map(|c| frame(c.start) + frame(c.out) - frame(c.r#in))
        .max()
        .unwrap_or(0);
    // f64 preserves integer PCM summation exactly for the bounded512 placements.
    let mut mix = vec![0.0f64; frames];
    for clip in &project.clips {
        let take = project.take(&clip.take_id)?;
        let pcm = source(&take.asset)?;
        require(
            pcm.len() as u64 == take.asset.frames,
            "Asset frame count changed",
        )?;
        let start = (clip.start * f64::from(RATE)).round() as usize;
        let begin = (clip.r#in * f64::from(RATE)).round() as usize;
        let end = (clip.out * f64::from(RATE)).round() as usize;
        require(
            begin < end && end <= pcm.len(),
            "Invalid source sample interval",
        )?;
        for (dest, sample) in mix.iter_mut().skip(start).zip(&pcm[begin..end]) {
            *dest += f64::from(*sample);
        }
    }
    let high = mix.iter().copied().fold(0.0f64, f64::max);
    let low = mix.iter().copied().fold(0.0f64, f64::min);
    let magnitude = high.max(-low);
    let normalized = high > 32767.0 || low < -32768.0;
    let gain = if normalized {
        0.99 * 32767.0 / magnitude
    } else {
        1.0
    };
    let mut wav = Cursor::new(Vec::with_capacity(44 + frames * 2));
    {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::new(&mut wav, spec)?;
        for sample in mix {
            writer.write_sample((sample * gain).round().clamp(-32768.0, 32767.0) as i16)?;
        }
        writer.finalize()?;
    }
    Ok(Export {
        wav: wav.into_inner(),
        frames: frames as u64,
        peak: magnitude / 32768.0,
        normalized,
    })
}
