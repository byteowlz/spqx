use super::*;
use std::io::Cursor;
fn apply(p: &Project, c: Command) -> Project {
    p.apply(&c).unwrap()
}
fn configured() -> Project {
    let p = Project::new("Test speech".into()).unwrap();
    let p = apply(
        &p,
        Command::VoiceAdd {
            name: "Fern".into(),
            binding: "legacy:af_alloy".into(),
            brief: "Existing reference".into(),
        },
    );
    apply(
        &p,
        Command::VoiceAssign {
            speaker_id: "narrator".into(),
            voice_id: p.voices[0].id.clone(),
        },
    )
}
fn fixture() -> Project {
    let mut p = apply(
        &configured(),
        Command::PassageAdd {
            text: "Hello".into(),
            speaker_id: "narrator".into(),
        },
    );
    let take = TakeInput {
        passage_id: p.passages[0].id.clone(),
        voice_id: p.voices[0].id.clone(),
        request_text: "Hello".into(),
        language: "en".into(),
        label: "A".into(),
        producer: "synthetic-unit-fixture".into(),
        asset: Asset {
            sha256: "a".repeat(64),
            frames: 24000,
            sample_rate: RATE,
        },
    };
    p = apply(&p, Command::TakeAttach { take });
    apply(
        &p,
        Command::ClipAdd {
            passage_id: p.passages[0].id.clone(),
            take_id: p.takes[0].id.clone(),
            start: Some(0.0),
        },
    )
}
fn wav(samples: &[i16]) -> Vec<u8> {
    let mut out = Cursor::new(vec![]);
    {
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: RATE,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut w = hound::WavWriter::new(&mut out, spec).unwrap();
        for s in samples {
            w.write_sample(*s).unwrap();
        }
        w.finalize().unwrap();
    }
    out.into_inner()
}
fn samples(bytes: Vec<u8>) -> Vec<i16> {
    hound::WavReader::new(Cursor::new(bytes))
        .unwrap()
        .into_samples()
        .map(|v| v.unwrap())
        .collect()
}
fn edit(store: &Store, id: &str, command: Command) -> Applied {
    store
        .mutate(
            store.inspect().unwrap().project.revision,
            id,
            Mutation::Apply { command },
        )
        .unwrap()
}
fn stored() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let s = Store::create(dir.path().join("project"), "Test".into()).unwrap();
    edit(
        &s,
        "voice",
        Command::VoiceAdd {
            name: "Fern".into(),
            binding: "legacy:af_alloy".into(),
            brief: "".into(),
        },
    );
    edit(
        &s,
        "assign",
        Command::VoiceAssign {
            speaker_id: "narrator".into(),
            voice_id: "v100".into(),
        },
    );
    edit(
        &s,
        "passage",
        Command::PassageAdd {
            text: "Hello".into(),
            speaker_id: "narrator".into(),
        },
    );
    (dir, s)
}
fn take_input(p: &Project) -> TakeMetadata {
    TakeMetadata {
        passage_id: p.passages[0].id.clone(),
        voice_id: p.voices[0].id.clone(),
        request_text: p.passages[0].text.clone(),
        language: "en".into(),
        label: "A".into(),
        producer: "unit-test-import".into(),
    }
}
#[test]
fn empty_startup_has_cast_but_no_fake_audio() {
    let p = Project::new("New".into()).unwrap();
    assert_eq!(p.speakers.len(), 2);
    assert!(p.takes.is_empty() && p.clips.is_empty() && p.voices.is_empty());
}
#[test]
fn fixture_version_is_not_silently_migrated() {
    let mut p = fixture();
    p.version = 1;
    assert_eq!(p.validate().unwrap_err().code, "UNSUPPORTED_VERSION");
}
#[test]
fn failed_command_cannot_mutate_input() {
    let p = fixture();
    let before = p.clone();
    assert!(p
        .apply(&Command::ClipMove {
            id: p.clips[0].id.clone(),
            start: f64::NAN
        })
        .is_err());
    assert_eq!(p, before);
}
#[test]
fn unknown_json_properties_and_missing_timing_fail() {
    assert!(
        serde_json::from_str::<Command>(r#"{"type":"title","value":"x","hidden":true}"#).is_err()
    );
    assert!(serde_json::from_str::<Command>(
        r#"{"type":"take.replace","clipId":"c1","takeId":"t1"}"#
    )
    .is_err());
}
#[test]
fn cast_text_changes_mark_stale_without_touching_takes() {
    let p = fixture();
    let q = apply(
        &p,
        Command::Text {
            id: p.passages[0].id.clone(),
            value: "Changed".into(),
        },
    );
    assert!(q.stale(&q.clips[0]).unwrap());
    assert_eq!(q.takes, p.takes);
}
#[test]
fn split_retains_source_and_other_placements() {
    let p = fixture();
    let q = apply(
        &p,
        Command::ClipSplit {
            id: p.clips[0].id.clone(),
            at: 0.4,
        },
    );
    assert_eq!(q.clips.len(), 2);
    assert_eq!(q.takes, p.takes);
    assert!((q.clips[0].out - q.clips[1].r#in).abs() < 1e-9);
    assert_eq!(q.clips[1].start, 0.4);
    assert!(p
        .apply(&Command::ClipSplit {
            id: p.clips[0].id.clone(),
            at: 0.01
        })
        .is_err());
}
#[test]
fn replacement_preserve_and_ripple_are_distinct() {
    let mut p = fixture();
    let mut t = p.takes[0].clone();
    t.id = "alternate".into();
    t.asset.frames = 48000;
    p.takes.push(t);
    let mut c = p.clips[0].clone();
    c.id = "later".into();
    c.start = 2.0;
    p.clips.push(c);
    let preserve = apply(
        &p,
        Command::TakeReplace {
            clip_id: p.clips[0].id.clone(),
            take_id: "alternate".into(),
            mode: Timing::Preserve,
        },
    );
    let ripple = apply(
        &p,
        Command::TakeReplace {
            clip_id: p.clips[0].id.clone(),
            take_id: "alternate".into(),
            mode: Timing::Ripple,
        },
    );
    assert_eq!(preserve.clips[1].start, 2.0);
    assert_eq!(ripple.clips[1].start, 3.0);
    assert_eq!(p.clips[0].out, 1.0);
}
#[test]
fn cross_speaker_move_requires_real_take_and_remembers_trims() {
    let p = fixture();
    let mut p = apply(
        &p,
        Command::VoiceAdd {
            name: "Slate".into(),
            binding: "legacy:af_aoede".into(),
            brief: "".into(),
        },
    );
    let other = p.voices[1].id.clone();
    p = apply(
        &p,
        Command::VoiceAssign {
            speaker_id: "mara".into(),
            voice_id: other.clone(),
        },
    );
    let id = p.clips[0].id.clone();
    assert_eq!(
        p.apply(&Command::ClipSpeaker {
            id: id.clone(),
            speaker_id: "mara".into(),
            start: None
        })
        .unwrap_err()
        .code,
        "TAKE_REQUIRED"
    );
    let mut take = p.takes[0].clone();
    take.voice_id = other;
    take.id = "other_take".into();
    p.takes.push(take);
    p = apply(
        &p,
        Command::ClipTrim {
            id: id.clone(),
            r#in: 0.1,
            out: 0.8,
        },
    );
    let original = p.clone();
    p = apply(
        &p,
        Command::ClipSpeaker {
            id: id.clone(),
            speaker_id: "mara".into(),
            start: Some(1.0),
        },
    );
    assert_eq!(p.passages, original.passages);
    assert!(!p.stale(&p.clips[0]).unwrap());
    p = apply(
        &p,
        Command::ClipSpeaker {
            id,
            speaker_id: "narrator".into(),
            start: None,
        },
    );
    assert_eq!(p.clips[0].r#in, 0.1);
    assert_eq!(p.clips[0].out, 0.8);
    assert_eq!(p.clips[0].take_id, original.clips[0].take_id);
}
#[test]
fn text_import_recognizes_only_existing_roles() {
    let p = apply(
        &configured(),
        Command::ScriptImport {
            text: "Mara: Hallo\r\n\r\nUnknown: retain this".into(),
        },
    );
    assert_eq!(p.passages[0].speaker_id, "mara");
    assert_eq!(p.passages[0].text, "Hallo");
    assert_eq!(p.passages[1].text, "Unknown: retain this");
}
#[test]
fn invalid_document_bounds_refs_and_hashes_fail() {
    let mut p = fixture();
    p.clips[0].out = 2.0;
    assert!(p.validate().is_err());
    p.clips[0].out = 1.0;
    p.takes[0].asset.sha256 = "../escape".into();
    assert!(p.validate().is_err());
}
#[test]
fn genuinely_read_only_inspection_and_plan() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing");
    assert!(Store::at(&path).inspect().is_err());
    assert!(!path.exists());
    let s = Store::create(&path, "New".into()).unwrap();
    let file = path.join("project.json");
    let before = std::fs::read(&file).unwrap();
    let stamp = std::fs::metadata(&file).unwrap().modified().unwrap();
    for _ in 0..3 {
        s.inspect().unwrap();
        s.plan(&Command::Title {
            value: "Plan only".into(),
        })
        .unwrap();
    }
    assert_eq!(std::fs::read(&file).unwrap(), before);
    assert_eq!(std::fs::metadata(file).unwrap().modified().unwrap(), stamp);
}
#[test]
fn durable_receipts_survive_restart_and_return_current_state() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::create(d.path().join("p"), "A".into()).unwrap();
    let op = Mutation::Apply {
        command: Command::Title { value: "B".into() },
    };
    let first = s.mutate(1, "same", op.clone()).unwrap();
    assert!(!first.replayed);
    edit(&s, "newer", Command::Title { value: "C".into() });
    let reopened = Store::at(s.root());
    let replay = reopened.mutate(1, "same", op).unwrap();
    assert!(replay.replayed);
    assert_eq!(replay.operation_revision, 2);
    assert_eq!(replay.view.project.title, "C");
    assert_eq!(
        reopened.mutate(1, "same", Mutation::Undo).unwrap_err().code,
        "REQUEST_ID_CONFLICT"
    );
    assert_eq!(
        reopened
            .mutate(1, "fresh", Mutation::Undo)
            .unwrap_err()
            .code,
        "STALE_REVISION"
    );
}
#[test]
fn undo_redo_are_durable_and_revisions_increase() {
    let (_d, s) = stored();
    let old = s.inspect().unwrap().project;
    let x = s.mutate(old.revision, "undo", Mutation::Undo).unwrap();
    assert!(x.view.project.passages.is_empty());
    let y = Store::at(s.root())
        .mutate(x.view.project.revision, "redo", Mutation::Redo)
        .unwrap();
    assert_eq!(y.view.project.passages, old.passages);
    assert!(y.view.project.revision > old.revision);
}
#[test]
fn concurrent_expected_revision_has_one_winner() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::create(d.path().join("p"), "A".into()).unwrap();
    let handles: Vec<_> = (0..2)
        .map(|i| {
            let s = s.clone();
            std::thread::spawn(move || {
                s.mutate(
                    1,
                    &format!("r{i}"),
                    Mutation::Apply {
                        command: Command::Title {
                            value: format!("{i}"),
                        },
                    },
                )
            })
        })
        .collect();
    let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert_eq!(
        results
            .iter()
            .filter(|r| r.as_ref().is_err_and(|e| e.code == "STALE_REVISION"))
            .count(),
        1
    );
}
#[test]
fn retained_asset_reopens_and_exports_pcm_exactly() {
    let (_d, s) = stored();
    let p = s.inspect().unwrap().project;
    let pcm: Vec<i16> = (0..24000)
        .map(|i| match i % 4 {
            0 => -32768,
            1 => 32767,
            2 => -1234,
            _ => 4321,
        })
        .collect();
    let imported = s
        .import_take(p.revision, "take", take_input(&p), &wav(&pcm))
        .unwrap();
    let p = imported.view.project;
    edit(
        &s,
        "place",
        Command::ClipAdd {
            passage_id: p.passages[0].id.clone(),
            take_id: p.takes[0].id.clone(),
            start: Some(0.0),
        },
    );
    let reopened = Store::at(s.root());
    let export = reopened.export().unwrap();
    assert!(!export.normalized);
    assert_eq!(export.frames, 24000);
    assert_eq!(samples(export.wav), pcm);
}
#[test]
fn trim_gap_and_overlap_export_have_actual_sample_assertions() {
    let mut p = fixture();
    p.clips[0].r#in = 0.1;
    p.clips[0].out = 0.3;
    p.clips[0].start = 0.1;
    let export = crate::render::render(&p, |_| Ok(vec![1000; 24000])).unwrap();
    let out = samples(export.wav);
    assert_eq!(out.len(), 7200);
    assert!(out[..2400].iter().all(|&x| x == 0));
    assert!(out[2400..7200].iter().all(|&x| x == 1000));
    let mut c = p.clips[0].clone();
    c.id = "second".into();
    p.clips.push(c);
    let x = crate::render::render(&p, |_| Ok(vec![20000; 24000])).unwrap();
    assert!(x.normalized);
    assert_eq!(x.peak, 40000.0 / 32768.0);
    assert!(samples(x.wav)[2400..7200].iter().all(|&s| s == 32439));
}
#[test]
fn truncated_or_mismatched_audio_cannot_become_a_take() {
    let (_d, s) = stored();
    let p = s.inspect().unwrap().project;
    let before = std::fs::read(s.root().join("project.json")).unwrap();
    let mut data = wav(&vec![100; 24000]);
    data.truncate(100);
    assert!(s
        .import_take(p.revision, "bad", take_input(&p), &data)
        .is_err());
    assert_eq!(
        std::fs::read(s.root().join("project.json")).unwrap(),
        before
    );
    assert_eq!(
        std::fs::read_dir(s.root().join("assets")).unwrap().count(),
        0
    );
}
#[test]
fn duplicate_import_is_a_receipt_not_another_take() {
    let (_d, s) = stored();
    let p = s.inspect().unwrap().project;
    let input = take_input(&p);
    let data = wav(&vec![1000; 24000]);
    let a = s
        .import_take(p.revision, "take", input.clone(), &data)
        .unwrap();
    let b = Store::at(s.root())
        .import_take(p.revision, "take", input, &data)
        .unwrap();
    assert!(b.replayed);
    assert_eq!(a.created_ids, b.created_ids);
    assert_eq!(b.view.project.takes.len(), 1);
    assert_eq!(
        std::fs::read_dir(s.root().join("assets")).unwrap().count(),
        1
    );
}
#[test]
fn corrupt_asset_is_not_exported() {
    let (_d, s) = stored();
    let p = s.inspect().unwrap().project;
    let x = s
        .import_take(p.revision, "take", take_input(&p), &wav(&vec![100; 24000]))
        .unwrap();
    let p = x.view.project;
    let asset = &p.takes[0].asset;
    std::fs::write(
        s.root()
            .join("assets")
            .join(format!("{}.wav", asset.sha256)),
        wav(&vec![200; 24000]),
    )
    .unwrap();
    assert!(s.read_asset(asset).is_err());
}
#[cfg(unix)]
#[test]
fn project_files_and_assets_cannot_be_symlinks() {
    use std::os::unix::fs::symlink;
    let (_d, s) = stored();
    let state = s.root().join("project.json");
    let moved = s.root().join("elsewhere.json");
    std::fs::rename(&state, &moved).unwrap();
    symlink(&moved, &state).unwrap();
    assert!(s.inspect().is_err());
}
