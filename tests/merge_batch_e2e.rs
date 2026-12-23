//! End-to-end tests for the `<group><n>…<End>` PDF merge batch protocol.
//!
//! Spawns a real `convwatcher` subprocess with a pdf watcher whose merge rule
//! lives in `->merge/` and verifies:
//!   1. nothing is merged before the End file arrives, and after it the whole
//!      batch is consumed together (one output when qpdf is available, or all
//!      inputs marked `.error` when it is not);
//!   2. an incomplete batch (missing a middle member) is failed by
//!      `merge_timeout` instead of staying pending forever.
//!
//! Skips gracefully when the convwatcher binary or ffmpeg is missing.

use std::path::Path;
use std::time::Duration;

fn convwatcher_bin() -> Option<std::path::PathBuf> {
    let mut p = std::env::current_exe().unwrap();
    p.pop(); // deps/
    p.pop(); // debug/
    p.push("convwatcher");
    if p.exists() {
        return Some(p);
    }
    if std::env::var("CI").is_ok() {
        panic!("convwatcher binary is required in CI (build it before running tests)");
    }
    None
}

fn ffmpeg_path() -> Option<String> {
    let f = std::env::var("FFMPEG_PATH").unwrap_or_else(|_| "/opt/homebrew/bin/ffmpeg".to_string());
    let ok = Path::new(&f).exists();
    if !ok && std::env::var("CI").is_ok() {
        panic!("ffmpeg is required in CI");
    }
    ok.then_some(f)
}

fn qpdf_available() -> bool {
    std::process::Command::new("qpdf")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn poll<F: FnMut() -> bool>(mut f: F, timeout: Duration, tick: Duration) -> bool {
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if f() {
            return true;
        }
        std::thread::sleep(tick);
    }
    false
}

/// Write a minimal, structurally valid one-page PDF.
fn write_minimal_pdf(path: &Path) {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_string(),
    ];
    let mut pdf = String::from("%PDF-1.4\n");
    let mut offsets = Vec::new();
    for (i, obj) in objects.iter().enumerate() {
        offsets.push(pdf.len());
        pdf.push_str(&format!("{} 0 obj\n{}\nendobj\n", i + 1, obj));
    }
    let xref_offset = pdf.len();
    pdf.push_str(&format!("xref\n0 {}\n", objects.len() + 1));
    pdf.push_str("0000000000 65535 f \n");
    for off in &offsets {
        pdf.push_str(&format!("{:010} 00000 n \n", off));
    }
    pdf.push_str(&format!(
        "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
        objects.len() + 1,
        xref_offset
    ));
    std::fs::write(path, pdf).unwrap();
}

fn write_presets(config_dir: &Path) {
    for (name, content) in [
        ("video_codecs.yaml", "presets: {}\n"),
        ("audio_codecs.yaml", "presets: {}\n"),
        ("image_codecs.yaml", "presets: {}\n"),
        (
            "pdf_presets.yaml",
            "presets:\n  pdf_merge:\n    mode: merge\n    output_ext: .pdf\n",
        ),
        ("document_presets.yaml", "presets: {}\n"),
        ("custom_presets.yaml", "presets: {}\n"),
    ] {
        std::fs::write(config_dir.join(name), content).unwrap();
    }
}

fn config_yaml(ffmpeg: &str, watch: &str, output: &str, logs: &str, merge_timeout: &str) -> String {
    format!(
        r#"global:
  file_check_interval: 200ms
  stable_time: 300ms
  ffmpeg_path: {ffmpeg}
  max_concurrent: 1
  refresh_interval: 1s
  embedded_secret: ""
  embedded_scan_interval: 0
  merge_timeout: {merge_timeout}

  log:
    errors_file: {logs}/errors.log
    app_log_file: {logs}/app.log

  healthcheck:
    http_port: 0

  disk_space:
    check_interval: 60s
    threshold: 500

  history:
    persistent: false
    file: {logs}/history.json
    max_records: 50

watchers:
- name: merge_watcher
  watch_folder: {watch}
  output_folder: {output}
  type: pdf
  subfolders:
    - name: merge
  rules:
    - input_extensions: [.pdf]
      preset: pdf_merge
      subfolder: merge
"#
    )
}

struct Daemon {
    child: std::process::Child,
}

impl Daemon {
    fn spawn(bin: &Path, config: &Path, cwd: &Path) -> Self {
        let child = std::process::Command::new(bin)
            .args([
                "--config",
                config.to_str().unwrap(),
                "--no-daemon",
                "--level",
                "warn",
            ])
            .current_dir(cwd)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("failed to spawn convwatcher");
        Self { child }
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn has_output(dir: &Path) -> bool {
    std::fs::read_dir(dir)
        .map(|d| d.filter_map(|e| e.ok()).any(|e| e.path().is_file()))
        .unwrap_or(false)
}

#[test]
fn merge_batch_waits_for_end_and_consumes_every_file() {
    let bin = match convwatcher_bin() {
        Some(p) => p,
        None => {
            eprintln!("convwatcher binary not found — skipping merge batch test");
            return;
        }
    };
    let ffmpeg = match ffmpeg_path() {
        Some(p) => p,
        None => {
            eprintln!("ffmpeg unavailable — skipping merge batch test");
            return;
        }
    };
    let qpdf = qpdf_available();

    let tmp = std::env::temp_dir().join(format!("cw-merge-batch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let config_dir = tmp.join("config");
    let watch = tmp.join("watch");
    let output = tmp.join("output");
    let logs = tmp.join("logs");
    let merge_dir = watch.join("->merge");
    for d in [&config_dir, &watch, &output, &logs, &merge_dir] {
        std::fs::create_dir_all(d).unwrap();
    }
    write_presets(&config_dir);
    let config_path = config_dir.join("config.yaml");
    std::fs::write(
        &config_path,
        config_yaml(
            &ffmpeg,
            watch.to_str().unwrap(),
            output.to_str().unwrap(),
            logs.to_str().unwrap(),
            "10s",
        ),
    )
    .unwrap();

    let _daemon = Daemon::spawn(&bin, &config_path, &tmp);
    std::thread::sleep(Duration::from_secs(2));

    write_minimal_pdf(&merge_dir.join("a1-first.pdf"));
    write_minimal_pdf(&merge_dir.join("a2-second.pdf"));

    // Without the End file nothing may be merged or consumed.
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        !has_output(&output),
        "no merge may happen before the End file arrives"
    );
    assert!(
        !merge_dir.join("a1-first.pdf.error").exists(),
        "inputs must not be failed before the End file arrives"
    );

    write_minimal_pdf(&merge_dir.join("a3-End.pdf"));

    if qpdf {
        let merged = output.join("a_merged.pdf");
        let done = poll(
            || merged.exists(),
            Duration::from_secs(20),
            Duration::from_millis(300),
        );
        assert!(done, "End file should trigger the merge: {:?}", merged);
        // The End file is the last piece: three one-page PDFs -> three pages.
        let pages = std::process::Command::new("qpdf")
            .args(["--show-npages", merged.to_str().unwrap()])
            .output()
            .expect("qpdf --show-npages");
        assert_eq!(
            String::from_utf8_lossy(&pages.stdout).trim(),
            "3",
            "merged PDF must contain all three files (End included)"
        );
        assert!(
            merge_dir.join("a1-first.pdf.done").exists()
                && merge_dir.join("a3-End.pdf.done").exists(),
            "every batch input must be consumed together"
        );
    } else {
        // Without qpdf the merge job fails, but only after End: every input
        // must be marked error together.
        let failed = poll(
            || {
                merge_dir.join("a1-first.pdf.error").exists()
                    && merge_dir.join("a2-second.pdf.error").exists()
                    && merge_dir.join("a3-End.pdf.error").exists()
            },
            Duration::from_secs(20),
            Duration::from_millis(300),
        );
        assert!(
            failed,
            "without qpdf the batch must fail after End, marking all inputs"
        );
    }

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn incomplete_merge_batch_times_out_to_error() {
    let bin = match convwatcher_bin() {
        Some(p) => p,
        None => {
            eprintln!("convwatcher binary not found — skipping merge timeout test");
            return;
        }
    };
    let ffmpeg = match ffmpeg_path() {
        Some(p) => p,
        None => {
            eprintln!("ffmpeg unavailable — skipping merge timeout test");
            return;
        }
    };

    let tmp = std::env::temp_dir().join(format!("cw-merge-timeout-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let config_dir = tmp.join("config");
    let watch = tmp.join("watch");
    let output = tmp.join("output");
    let logs = tmp.join("logs");
    let merge_dir = watch.join("->merge");
    for d in [&config_dir, &watch, &output, &logs, &merge_dir] {
        std::fs::create_dir_all(d).unwrap();
    }
    write_presets(&config_dir);
    let config_path = config_dir.join("config.yaml");
    std::fs::write(
        &config_path,
        config_yaml(
            &ffmpeg,
            watch.to_str().unwrap(),
            output.to_str().unwrap(),
            logs.to_str().unwrap(),
            "2s",
        ),
    )
    .unwrap();

    let _daemon = Daemon::spawn(&bin, &config_path, &tmp);
    std::thread::sleep(Duration::from_secs(2));

    // a2 is missing: the batch must be failed by merge_timeout (2s).
    write_minimal_pdf(&merge_dir.join("a1-first.pdf"));
    write_minimal_pdf(&merge_dir.join("a3-End.pdf"));

    let failed = poll(
        || {
            merge_dir.join("a1-first.pdf.error").exists()
                && merge_dir.join("a3-End.pdf.error").exists()
        },
        Duration::from_secs(20),
        Duration::from_millis(300),
    );

    assert!(
        failed,
        "incomplete batch should be marked error after merge_timeout"
    );
    assert!(
        !has_output(&output),
        "an incomplete batch must never produce an output"
    );

    let _ = std::fs::remove_dir_all(&tmp);
}
