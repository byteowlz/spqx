use super::*;
fn bytes(kind: u8, id: u32, payload: &[u8]) -> Vec<u8> {
    let mut writer = BinaryWriter::new(Vec::new());
    writer.write_frame(kind, id, payload).unwrap();
    writer.inner
}
#[test]
fn reader_preserves_legacy_queue_and_cancel_ids_and_reports_eof() {
    let mut input = bytes(1, 11, b"legacy");
    input.extend(bytes(2, 12, &[]));
    input.extend(bytes(4, 13, br#"{"version":2,"text":"new"}"#));
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(Mutex::new(HashSet::new()));
    let shutdown = Arc::new(AtomicBool::new(false));
    receive_requests(
        &mut input.as_slice(),
        tx,
        Arc::clone(&cancel),
        Arc::clone(&shutdown),
    );
    let events = rx.into_iter().collect::<Vec<_>>();
    assert!(matches!(&events[0],ReaderEvent::Frame(f) if f.request_id==11 && f.frame_type==1));
    assert!(matches!(&events[1],ReaderEvent::Frame(f) if f.request_id==13 && f.frame_type==4));
    assert!(matches!(
        &events[2],
        ReaderEvent::Exit {
            reason: "stdin_eof",
            error: None
        }
    ));
    assert!(cancel.lock().unwrap().contains(&12));
    assert!(!shutdown.load(Ordering::Acquire));
}
#[test]
fn shutdown_and_corrupt_input_cancel_active_work_and_carry_a_reason() {
    for (input, reason) in [
        (bytes(3, 0, &[]), "shutdown_frame"),
        (vec![1, 0], "input_error"),
    ] {
        let (tx, rx) = mpsc::channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        receive_requests(
            &mut input.as_slice(),
            tx,
            Arc::new(Mutex::new(HashSet::new())),
            Arc::clone(&shutdown),
        );
        assert!(shutdown.load(Ordering::Acquire));
        assert!(matches!(rx.recv().unwrap(),ReaderEvent::Exit{reason:r,..} if r==reason));
    }
}
#[test]
fn pcm_frames_and_padding_keep_the_old_wire_layout() {
    let mut writer = BinaryWriter::new(Vec::new());
    let mut stream = PcmStreamer::new(24000, 4);
    stream.push(&[0.25; 10], 24000, 77, &mut writer).unwrap();
    stream.finish(77, &mut writer).unwrap();
    assert_eq!(stream.audio_samples, 10);
    let mut data = writer.inner.as_slice();
    let mut pcm = Vec::new();
    while !data.is_empty() {
        assert_eq!(data[0], 3);
        assert_eq!(u32::from_le_bytes(data[1..5].try_into().unwrap()), 77);
        let len = u32::from_le_bytes(data[5..9].try_into().unwrap()) as usize;
        assert_eq!(len, 8);
        pcm.extend_from_slice(&data[9..9 + len]);
        data = &data[9 + len..];
    }
    let mut expected = i16_bytes(&[8192; 10]);
    expected.extend_from_slice(&[0; 4]);
    assert_eq!(pcm, expected);
}
#[test]
fn exit_diagnostics_cover_normal_failure_and_native_exit() {
    for (mode, expected, code) in [
        ("eof", "reason=stdin_eof", 0),
        ("shutdown", "reason=shutdown_frame", 0),
        ("failure", "synthetic failure", 0),
        ("native", "reason=unreported_process_exit", 23),
    ] {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "worker::tests::exit_child",
                "--ignored",
                "--nocapture",
            ])
            .env("SPQX_WORKER_EXIT_TEST", mode)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(code));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(expected),
            "{mode}: expected {expected:?}; stderr={stderr:?}"
        );
    }
}
#[test]
#[ignore = "subprocess helper for exit diagnostics"]
fn exit_child() {
    let mode = std::env::var("SPQX_WORKER_EXIT_TEST").unwrap();
    let result = exit::run(|| match mode.as_str() {
        "eof" => Ok("stdin_eof"),
        "shutdown" => Ok("shutdown_frame"),
        "failure" => Err(anyhow::anyhow!("synthetic failure")),
        "native" => exit::exit_via_crt(23),
        _ => panic!("bad test mode"),
    });
    assert_eq!(result.is_err(), mode == "failure");
}
