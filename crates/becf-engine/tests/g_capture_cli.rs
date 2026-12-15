//! G 线集成测试：CLI、文件名、PNG 落盘、默认关闭调度和报告 JSON 骨架。
//!
//! 不依赖具体游戏场景；逐节点像素统计的手算交叉验证在
//! `becf-core::render_report` 单元测试中完成。

use becf_core::framebuffer::Framebuffer;
use becf_core::render_report::{
    analyze_pixels, NodeMeta, PixelTrace, RenderReport,
};
use becf_engine::capture::{
    numbered_outputs, CaptureConfig, CaptureSession, CaptureSource,
};
use std::path::PathBuf;

struct EmptySource;
impl CaptureSource for EmptySource {}

#[test]
fn cli_defaults_and_camera() {
    let cfg = CaptureConfig::from_args([
        "--play".into(),
        "--game".into(),
        "empty".into(),
        "--capture".into(),
        "docs/shots/cap.png".into(),
    ])
    .unwrap();
    assert!(cfg.enabled);
    assert_eq!(cfg.after, 30);
    assert_eq!(cfg.overlap_top_n, 5);
    assert_eq!(cfg.camera, None);

    let cfg = CaptureConfig::from_args([
        "--capture".into(),
        "x.png".into(),
        "--capture-after=12".into(),
        "--capture-cam".into(),
        "1,2,3,4,5,6".into(),
        "--dump-scene".into(),
        "scene.json".into(),
        "--dump-scripts".into(),
        "scripts.json".into(),
        "--log-file".into(),
        "run.log".into(),
    ])
    .unwrap();
    assert_eq!(cfg.after, 12);
    assert_eq!(cfg.camera, Some([1.0, 2.0, 3.0, 4.0, 5.0, 6.0]));
    assert_eq!(cfg.dump_scene.unwrap(), PathBuf::from("scene.json"));
    assert_eq!(cfg.dump_scripts.unwrap(), PathBuf::from("scripts.json"));
    assert_eq!(cfg.log_file.unwrap(), PathBuf::from("run.log"));
}

#[test]
fn output_names_carry_backend_and_frame() {
    let (png, json) = numbered_outputs(
        &PathBuf::from("docs/shots/cap.png"),
        Some(&PathBuf::from("docs/shots/cap.json")),
        "gl",
        30,
    )
    .unwrap();
    assert_eq!(png.file_name().unwrap(), "cap_gl_f0030.png");
    assert_eq!(json.file_name().unwrap(), "cap_gl_f0030.json");

    let (png, json) =
        numbered_outputs(&PathBuf::from("cap.png"), None, "vk", 1).unwrap();
    assert_eq!(png.file_name().unwrap(), "cap_vk_f0001.png");
    assert_eq!(json.file_name().unwrap(), "cap_vk_f0001.json");
}

#[test]
fn capture_session_fires_once_at_configured_frame() {
    let cfg = CaptureConfig {
        enabled: true,
        png: Some(PathBuf::from("cap.png")),
        after: 2,
        ..Default::default()
    };
    let mut session = CaptureSession::new(cfg);
    assert!(!session.tick());
    assert!(session.tick());
    assert_eq!(session.frame(), 2);
    assert!(!session.tick());
    assert_eq!(session.frame(), 3);
}

#[test]
fn writes_real_png_and_json_without_game_source() {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/g-capture-test");
    std::fs::create_dir_all(&dir).unwrap();
    let png = dir.join("cap.png");
    let json = dir.join("cap.json");
    let _ = std::fs::remove_file(&png);
    let _ = std::fs::remove_file(&json);

    let cfg = CaptureConfig {
        enabled: true,
        png: Some(png.clone()),
        json: Some(json.clone()),
        after: 1,
        camera: Some([0.0, 1.0, 2.0, 0.0, 0.0, 0.0]),
        ..Default::default()
    };
    let mut session = CaptureSession::new(cfg);
    assert!(session.tick());

    let mut fb = Framebuffer::new(8, 4);
    let artifacts = session
        .write_capture(&mut fb, Some(&mut EmptySource), "rust", None)
        .unwrap();
    assert!(artifacts.png.exists());
    assert!(artifacts.json.exists());

    let bytes = std::fs::read(&artifacts.png).unwrap();
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    assert!(bytes.windows(4).any(|w| w == b"IHDR"));
    assert!(bytes.windows(4).any(|w| w == b"IDAT"));
    assert!(bytes.windows(4).any(|w| w == b"IEND"));

    let text = std::fs::read_to_string(&artifacts.json).unwrap();
    let parsed = becf_json::parse(&text).expect("JSON 必须语法合法");
    assert_eq!(
        parsed.get("overlap_top_n").and_then(|v| v.as_f64()),
        Some(5.0)
    );
    assert!(text.contains("\"schema\": \"becf-capture-report/2\""));
    assert!(text.contains("\"backend\": \"rust\""));
    assert!(text.contains("\"frame\": 1"));
    assert!(text.contains("CaptureSource::capture_report 未实现"));
}

#[test]
fn pixel_analysis_sorts_overlap_by_pixels() {
    let width = 3;
    let height = 2;
    let writers = vec![0, 0, 1, 0, 1, 1];
    let depth = vec![0.9, 0.8, 0.7, 0.6, 0.5, 0.4];
    let nodes = vec![
        NodeMeta {
            name: "wall".into(),
            id: "wall".into(),
            ..Default::default()
        },
        NodeMeta {
            name: "character".into(),
            id: "char".into(),
            ..Default::default()
        },
    ];
    let trace = PixelTrace {
        colors: &[0; 6],
        depth: Some(&depth),
        writer: Some(&writers),
        layers: None,
        pair_hits: &[(0, 1, 2)],
    };
    let (rendered, overlap, _) = analyze_pixels(width, height, &trace, &nodes, 5);
    assert_eq!(rendered[0].pixels, Some(3));
    assert_eq!(rendered[1].pixels, Some(3));
    assert_eq!(overlap.len(), 1);
    assert_eq!(overlap[0].pixels, Some(2));
    assert!((overlap[0].ratio.unwrap() - 2.0 / 6.0).abs() < 1e-9);
    assert!((overlap[0].ratio_a.unwrap() - 2.0 / 3.0).abs() < 1e-9);
    assert!((overlap[0].ratio_b.unwrap() - 2.0 / 3.0).abs() < 1e-9);

    let report = RenderReport::new(7, "gl", width, height);
    let json = report.to_json_pretty();
    assert!(json.contains("\"overlap_sort_by\": \"pixels_desc_then_name\""));
    assert!(json.contains("\"overlap_top_n\": 5"));
}
