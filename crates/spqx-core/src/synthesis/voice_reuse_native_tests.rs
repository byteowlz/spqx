use super::*;
#[test]
#[ignore = "requires SPQX_TEST_VOICE_BANK JSON with model/first/second registry directories and admitted Metal capacity"]
fn admitted_reference_voices_share_one_model_and_encoders() {
    #[derive(serde::Deserialize)]
    struct Inputs {
        model: std::path::PathBuf,
        first: std::path::PathBuf,
        second: std::path::PathBuf,
    }
    let path = std::env::var_os("SPQX_TEST_VOICE_BANK").expect("explicit native fixture required");
    let inputs: Inputs = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let first = std::fs::read_to_string(inputs.first.join("reference.txt")).unwrap();
    let second = std::fs::read_to_string(inputs.second.join("reference.txt")).unwrap();
    let base = NativeSession::load(
        &inputs.model,
        &inputs.first.join("reference.wav"),
        first.trim(),
        "english",
        &EngineOptions::default(),
        true,
    )
    .unwrap();
    let alternate = base
        .prepare_reference(
            &inputs.second.join("reference.wav"),
            second.trim(),
            "english",
        )
        .unwrap();
    let german = alternate.prepare_language("german").unwrap();
    for other in [&alternate, &german] {
        assert!(std::rc::Rc::ptr_eq(&base.inference, &other.inference));
        assert!(std::rc::Rc::ptr_eq(
            base.encoders.as_ref().unwrap(),
            other.encoders.as_ref().unwrap()
        ));
    }
    assert_eq!(std::rc::Rc::strong_count(&base.inference), 3);
    let a = base.reference_data.as_ref().unwrap();
    let b = alternate.reference_data.as_ref().unwrap();
    assert_ne!(a.audio_sha256, b.audio_sha256);
    assert_eq!(b.codes, german.reference_data.as_ref().unwrap().codes);
}
