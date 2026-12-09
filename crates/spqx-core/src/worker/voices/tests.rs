use super::*;
use std::cell::Cell;
struct Fake {
    model: Rc<()>,
    text: String,
    language: String,
}
struct Fixture {
    root: tempfile::TempDir,
    bank: VoiceBank<Fake>,
    prepares: Cell<usize>,
    language_prepares: Cell<usize>,
}
impl Fixture {
    fn new(capacity: usize) -> Self {
        let root = tempfile::tempdir().unwrap();
        for name in ["a", "b", "c", "d"] {
            let dir = root.path().join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("reference.wav"), name.as_bytes()).unwrap();
            std::fs::write(dir.join("reference.txt"), format!("reference {name}")).unwrap();
        }
        let reference = Reference::named(root.path(), "a").unwrap();
        let default = Fake {
            model: Rc::new(()),
            text: reference.text.clone(),
            language: "english".into(),
        };
        let bank = VoiceBank::new(
            default,
            reference,
            "english",
            Some(VoiceRegistry {
                directory: root.path().into(),
                capacity,
            }),
        )
        .unwrap();
        Self {
            root,
            bank,
            prepares: Cell::new(0),
            language_prepares: Cell::new(0),
        }
    }
    fn select(&mut self, name: Option<&str>, language: Option<&str>) -> Selected<Fake> {
        let count = &self.prepares;
        let languages = &self.language_prepares;
        self.bank
            .select(
                name,
                language,
                true,
                |base, reference, language, same_source| {
                    if same_source {
                        languages.set(languages.get() + 1);
                        assert_eq!(base.text, reference.text);
                    } else {
                        count.set(count.get() + 1);
                    }
                    Ok(Fake {
                        model: Rc::clone(&base.model),
                        text: reference.text.clone(),
                        language: language.into(),
                    })
                },
            )
            .unwrap()
    }
}
#[test]
fn one_model_lru_and_legacy_default_are_isolated() {
    let mut f = Fixture::new(2);
    let alias = f.root.path().join("voix-é");
    std::fs::create_dir(&alias).unwrap();
    std::fs::copy(
        f.root.path().join("a/reference.wav"),
        alias.join("reference.wav"),
    )
    .unwrap();
    std::fs::copy(
        f.root.path().join("a/reference.txt"),
        alias.join("reference.txt"),
    )
    .unwrap();
    assert!(f.select(Some("voix-é"), None).cache_hit);
    let default = f.select(None, None);
    let b = f.select(Some("b"), None);
    assert!(!b.cache_hit && b.voice_changed);
    assert!(Rc::ptr_eq(&default.session.model, &b.session.model));
    assert!(f.select(Some("b"), None).cache_hit);
    f.select(Some("c"), None);
    assert!(f.select(Some("b"), None).cache_hit);
    f.select(Some("d"), None);
    assert!(!f.select(Some("c"), None).cache_hit);
    assert_eq!(f.prepares.get(), 4);
    let old = f.bank.legacy();
    assert_eq!(old.session.text, "reference a");
    assert!(old.voice_changed);
    assert!(Rc::ptr_eq(&old.session, &default.session));
}
#[test]
fn language_prefixes_reuse_encoded_reference_and_language_is_part_of_key() {
    let mut f = Fixture::new(3);
    let b = f.select(Some("b"), Some("german"));
    let english = f.select(Some("b"), Some("english"));
    assert!(!english.cache_hit && english.voice_changed);
    assert_eq!(english.session.language, "english");
    assert!(Rc::ptr_eq(&b.session.model, &english.session.model));
    assert_eq!((f.prepares.get(), f.language_prepares.get()), (1, 1));
    assert!(f.select(Some("b"), Some("german")).cache_hit);
    assert_eq!(f.bank.legacy().session.language, "english");
}
#[test]
fn content_changes_invalidate_and_zero_capacity_never_retains() {
    let mut f = Fixture::new(2);
    f.select(Some("b"), None);
    std::fs::write(f.root.path().join("b/reference.wav"), b"different audio").unwrap();
    assert!(!f.select(Some("b"), None).cache_hit);
    std::fs::write(f.root.path().join("b/reference.txt"), b"new transcript").unwrap();
    assert!(!f.select(Some("b"), None).cache_hit);
    assert_eq!(f.prepares.get(), 3);
    let mut disabled = Fixture::new(0);
    assert!(!disabled.select(Some("b"), None).cache_hit);
    assert!(!disabled.select(Some("b"), None).cache_hit);
    assert!(disabled.bank.entries.is_empty());
}
#[test]
fn bad_names_unavailable_engine_and_changed_preparation_do_not_fall_back() {
    let mut f = Fixture::new(2);
    for bad in ["../a", "/a", "..", "a/b", "bad:drive", "missing", ""] {
        assert!(f
            .bank
            .select(Some(bad), None, true, |_, _, _, _| panic!(
                "must not prepare"
            ))
            .is_err());
    }
    assert!(f
        .bank
        .select(Some("b"), None, false, |_, _, _, _| panic!(
            "must not prepare"
        ))
        .is_err());
    assert!(f
        .bank
        .select(Some("b"), None, true, |base, r, l, _| {
            std::fs::write(&r.wav, b"mutated during preparation").unwrap();
            Ok(Fake {
                model: Rc::clone(&base.model),
                text: r.text.clone(),
                language: l.into(),
            })
        })
        .is_err());
    assert!(f.bank.entries.is_empty());
    assert_eq!(f.bank.legacy().session.text, "reference a");
}
