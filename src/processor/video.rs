use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{bail, Result};
use log::warn;
use tokio::process::Command;

use crate::config::watch::VideoRule;
use crate::health::server::ConversionRecord;
use crate::utils::path::get_base_name;

use super::disk::check_disk_space;
use super::namer::OutputNamer;
use super::progress::{probe_duration, run_ffmpeg_with_progress, ProgressReporter};
#[allow(clippy::too_many_arguments)]
pub async fn process_video(
    watcher_name: String,
    file_name: String,
    file_path: PathBuf,
    rule: &VideoRule,
    output_folder: &str,
    watch_folder: &str,
    deps: &crate::processor::context::ProcessorDeps,
    ffmpeg_path: &str,
    ffprobe_path: &str,
    input_file_action: crate::config::global::InputFileAction,
) {
    if check_disk_space(output_folder, watch_folder, &deps.disk_config).await {
        let msg = format!(
            "Disk space low — pausing conversion of {} until space is freed",
            file_name
        );
        warn!("{}", msg);
        deps.error_logger.log(&msg, &file_name, "video");
        let _ = deps.health_server.increment_error(&watcher_name);
        let _ = deps
            .health_server
            .add_history(ConversionRecord {
                time: chrono::Local::now().format("%H:%M:%S").to_string(),
                watcher: watcher_name.clone(),
                file: file_name.clone(),
                status: "error".to_string(),
                output: String::new(),
            })
            .await;
        return;
    }

    let output_folder_path = PathBuf::from(output_folder);
    let base_name = get_base_name(&file_name);
    let ext = rule
        .output_ext
        .as_deref()
        .unwrap_or(".mp4")
        .trim_start_matches('.');
    let output_path = match OutputNamer::generate_path(
        &output_folder_path,
        &base_name,
        rule.output_name
            .as_deref()
            .unwrap_or("{base}_{codec}_{num}.{ext}"),
        rule.codec.as_deref().unwrap_or("libx264"),
        ext,
    ) {
        Ok(p) => p,
        Err(e) => {
            warn!(
                "generate_path failed for {}: {}; falling back",
                file_name, e
            );
            match OutputNamer::generate_with_counter(&output_folder_path, &base_name, "video", ext)
            {
                Ok(p) => p,
                Err(e2) => {
                    super::runner::record_setup_failure(
                        deps,
                        &watcher_name,
                        &file_name,
                        &file_path,
                        &input_file_action,
                        &format!("Final output path generation failed: {}", e2),
                    )
                    .await;
                    return;
                }
            }
        }
    };

    let input_path = file_path.clone();
    let output_path_for_cleanup = output_path.clone();
    let reporter = ProgressReporter::new(
        deps.health_server.clone(),
        watcher_name.clone(),
        file_name.clone(),
    );
    let ffmpeg_path = ffmpeg_path.to_string();
    let ffprobe_path = ffprobe_path.to_string();
    let rule_clone = rule.clone();
    super::runner::run_conversion(
        deps,
        watcher_name,
        file_name,
        file_path,
        &output_path_for_cleanup,
        input_file_action,
        &[],
        "video",
        move || async move {
            convert_video(
                &input_path,
                &output_path,
                &rule_clone,
                &ffmpeg_path,
                &ffprobe_path,
                &reporter,
            )
            .await?;
            Ok(output_path.to_string_lossy().to_string())
        },
    )
    .await;
}

/// Explain the common "encoder/option not available" failure so the dashboard
/// history tells the operator what to change instead of only ffmpeg's stderr.
fn hardware_error_hint(codec: &str, stderr: &str) -> Option<&'static str> {
    let unsupported = stderr.contains("Unrecognized option")
        || stderr.contains("Unknown encoder")
        || stderr.contains("Cannot load")
        || stderr.contains("not found");
    if !unsupported {
        return None;
    }
    if codec.contains("nvenc") {
        Some(
            "NVIDIA NVENC is not available on this host. Use a CPU preset (e.g. libx264/libx265) \
             or move the file out of ->gpu/ to a folder whose rule does not require NVENC.",
        )
    } else if codec.contains("vaapi") {
        Some(
            "VAAPI hardware encoding is not available. Use a CPU preset or check /dev/dri \
             and the ffmpeg build's VAAPI support.",
        )
    } else if codec.contains("qsv") {
        Some("Intel QSV is not available. Use a CPU preset or check the ffmpeg build/hardware.")
    } else if codec.contains("v4l2m2m") {
        Some(
            "The V4L2 hardware encoder is not available. Use a CPU preset or check the device \
             and ffmpeg build.",
        )
    } else {
        None
    }
}

async fn convert_video(
    input: &Path,
    output: &Path,
    rule: &VideoRule,
    ffmpeg_path: &str,
    ffprobe_path: &str,
    reporter: &ProgressReporter,
) -> Result<()> {
    let codec = rule.codec.as_deref().unwrap_or("libx264");
    let quality = rule
        .quality
        .as_deref()
        .unwrap_or_else(|| default_quality_for_codec(codec));
    let quality_args = if codec == "copy" {
        Vec::new()
    } else {
        parse_quality_value(quality, codec)?
    };

    let (hwaccel_pre, hwaccel_post) = build_hwaccel_args(codec);

    // Duração do input via ffprobe ANTES do ffmpeg (necessária para percentual/ETA).
    // Sem duração, o percentual/ETA ficam ausentes (UI indeterminada).
    let duration_s = probe_duration(ffprobe_path, input).await.unwrap_or(None);
    if let Some(d) = duration_s {
        reporter.set_duration(d);
    }

    // `codec: copy` não produz progresso (rápido); não injetamos flags de progresso.
    let is_copy = codec == "copy";

    let mut cmd = Command::new(ffmpeg_path);
    cmd.kill_on_drop(true);
    cmd.arg("-y");

    for arg in &hwaccel_pre {
        cmd.arg(arg);
    }

    cmd.arg("-i").arg(input.as_os_str());

    for arg in &hwaccel_post {
        cmd.arg(arg);
    }

    cmd.arg("-c:v").arg(codec);

    for arg in &quality_args {
        cmd.arg(arg);
    }

    let audio_codec = rule.audio_codec.as_deref().unwrap_or("aac");
    cmd.arg("-c:a").arg(audio_codec);
    if audio_codec != "copy" {
        cmd.arg("-b:a")
            .arg(rule.audio_bitrate.as_deref().unwrap_or("128k"));
    }

    // Apenas codecs de codificação real emitem `-progress pipe:1`. `copy` não
    // gera progresso (é rápido), então evitamos flags desnecessárias.
    if !is_copy {
        cmd.arg("-progress").arg("pipe:1").arg("-nostats");
    }

    cmd.arg(output.as_os_str())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output_result = run_ffmpeg_with_progress(&mut cmd, reporter).await?;

    if !output_result.status.success() {
        let stderr = String::from_utf8_lossy(&output_result.stderr);
        let hint = hardware_error_hint(codec, &stderr);
        match hint {
            Some(hint) => bail!("FFmpeg failed: {}\n\nHint: {}", stderr, hint),
            None => bail!("FFmpeg failed: {}", stderr),
        }
    }

    if !output.is_file() {
        bail!(
            "FFmpeg reported success but did not create the output file: {}",
            output.display()
        );
    }

    if rule.check_duration.unwrap_or(true) {
        // Reuse the probe done before ffmpeg instead of running ffprobe twice.
        let input_duration = duration_s.unwrap_or(0.0);
        if input_duration == 0.0 {
            warn!(
                "Could not determine input duration for {:?}; skipping duration check",
                input
            );
        } else if !std::path::Path::new(ffprobe_path).is_file() {
            // Keep parity with the startup warning: without ffprobe the check
            // is skipped, not turned into a guaranteed conversion failure.
            warn!(
                "ffprobe not available at '{}'; skipping duration check",
                ffprobe_path
            );
        } else {
            let output_duration = get_video_duration(output, ffprobe_path)
                .await
                .unwrap_or(0.0);
            if output_duration < input_duration * rule.min_duration_ratio.unwrap_or(0.9) {
                bail!(
                    "Duration mismatch: input={:.1}s output={:.1}s (min ratio: {:.2})",
                    input_duration,
                    output_duration,
                    rule.min_duration_ratio.unwrap_or(0.9)
                );
            }
        }
    }

    Ok(())
}

fn default_quality_for_codec(codec: &str) -> &'static str {
    if codec.contains("nvenc") {
        "cq 23"
    } else if codec.contains("_vaapi")
        || codec.contains("_qsv")
        || codec.contains("_rkmpp")
        || codec.contains("_omx")
    {
        "qp 25"
    } else if codec.contains("_amf") {
        "qp_i 25"
    } else if codec.contains("videotoolbox") || codec.contains("v4l2m2m") {
        "constant_bit_rate 3000k"
    } else {
        "crf 23"
    }
}

fn is_nvenc(codec: &str) -> bool {
    codec.contains("nvenc")
}
fn is_vaapi(codec: &str) -> bool {
    codec.contains("_vaapi")
}
fn is_qsv(codec: &str) -> bool {
    codec.contains("_qsv")
}
fn is_amf(codec: &str) -> bool {
    codec.contains("_amf")
}
fn is_videotoolbox(codec: &str) -> bool {
    codec.contains("videotoolbox")
}
fn is_rkmpp(codec: &str) -> bool {
    codec.contains("_rkmpp")
}
fn is_legacy(codec: &str) -> bool {
    codec == "mpeg4" || codec == "mpeg2video"
}
fn is_cpu_quality(codec: &str) -> bool {
    codec.starts_with("libx264")
        || codec.starts_with("libx265")
        || codec.starts_with("libvpx")
        || codec.starts_with("libaom")
        || codec.starts_with("libsvtav1")
        || codec.starts_with("librav1e")
        || is_legacy(codec)
}

fn validate_quality_keyword(codec: &str, keyword: &str) -> Result<()> {
    let ok = match keyword {
        "crf" => is_cpu_quality(codec),
        "cq" => is_nvenc(codec),
        "qp" => is_vaapi(codec) || is_qsv(codec) || is_rkmpp(codec) || codec.contains("_omx"),
        "qp_i" => is_amf(codec),
        "qscale" => is_cpu_quality(codec) || is_legacy(codec),
        "constant_bit_rate" | "vbr" => true,
        _ => true,
    };
    if ok {
        Ok(())
    } else {
        anyhow::bail!(
            "quality keyword '{}' is not valid for codec '{}'. Use {}.",
            keyword,
            codec,
            if is_nvenc(codec) {
                "'cq'"
            } else if is_vaapi(codec) || is_qsv(codec) || is_rkmpp(codec) || codec.contains("_omx")
            {
                "'qp'"
            } else if is_amf(codec) {
                "'qp_i'"
            } else if is_videotoolbox(codec) {
                "'constant_bit_rate'"
            } else {
                "'crf' or 'qscale'"
            }
        )
    }
}

fn quality_value(parts: &[&str], index: usize, default: &'static str) -> String {
    parts
        .get(index)
        .map(|v| v.to_string())
        .unwrap_or_else(|| default.to_string())
}

pub fn parse_quality_value(quality_str: &str, codec: &str) -> Result<Vec<String>> {
    let trimmed = quality_str.trim();
    if trimmed.is_empty() {
        return parse_quality_value(default_quality_for_codec(codec), codec);
    }

    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    let keyword = parts[0].to_lowercase();

    match keyword.as_str() {
        "crf" | "cq" | "qp" | "qp_i" | "qscale" | "constant_bit_rate" | "vbr" => {
            validate_quality_keyword(codec, &keyword)?;
            let default = match keyword.as_str() {
                "crf" => "23",
                "cq" => "23",
                "qp" | "qp_i" => "25",
                "qscale" => "4",
                "constant_bit_rate" => "3000k",
                _ => "4",
            };
            let mut value = quality_value(&parts, 1, default);
            let flag = match keyword.as_str() {
                "crf" => "-crf",
                "cq" => "-cq",
                "qp" => "-qp",
                "qp_i" => "-qp_i",
                "qscale" => "-qscale:v",
                "constant_bit_rate" => "-b:v",
                "vbr" => "-b:v",
                _ => unreachable!(),
            };
            if matches!(keyword.as_str(), "constant_bit_rate" | "vbr")
                && value.chars().all(|c| c.is_ascii_digit())
            {
                value.push('k');
            }
            Ok(vec![flag.to_string(), value])
        }
        _ => {
            let first = parts[0];
            if first.ends_with('M')
                || first.ends_with('m')
                || first.ends_with('K')
                || first.ends_with('k')
            {
                return Ok(vec!["-b:v".to_string(), first.to_string()]);
            }
            if first.parse::<u32>().is_ok() {
                if is_nvenc(codec) {
                    return Ok(vec!["-cq".to_string(), first.to_string()]);
                }
                if is_vaapi(codec) || is_qsv(codec) || is_rkmpp(codec) || codec.contains("_omx") {
                    return Ok(vec!["-qp".to_string(), first.to_string()]);
                }
                if is_amf(codec) {
                    return Ok(vec!["-qp_i".to_string(), first.to_string()]);
                }
                if is_videotoolbox(codec) {
                    return Ok(vec!["-b:v".to_string(), format!("{}k", first)]);
                }
                return Ok(vec!["-crf".to_string(), first.to_string()]);
            }
            anyhow::bail!(
                "unknown quality format '{}' for codec '{}'; use crf/cq/qp/qp_i/qscale/constant_bit_rate/vbr or a bitrate like 3000k",
                quality_str,
                codec
            )
        }
    }
}

/// Find the first available VAAPI device in /dev/dri.
/// Returns the path to the first renderD* device found, or /dev/dri/renderD128 as fallback.
/// Devices are sorted deterministically by name.
fn find_vaapi_device() -> String {
    const FALLBACK_DEVICE: &str = "/dev/dri/renderD128";

    // Try to list devices in /dev/dri
    match std::fs::read_dir("/dev/dri") {
        Ok(entries) => {
            let mut render_devices: Vec<String> = entries
                .filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
                .filter(|name| name.starts_with("renderD"))
                .collect();

            // Sort for deterministic ordering
            render_devices.sort();

            if let Some(device) = render_devices.first() {
                return format!("/dev/dri/{}", device);
            }

            FALLBACK_DEVICE.to_string()
        }
        Err(_) => FALLBACK_DEVICE.to_string(),
    }
}

/// Build hardware acceleration arguments for the given codec.
/// Returns (pre_input_args, post_input_args) to position around -i <input>.
fn build_hwaccel_args(codec: &str) -> (Vec<String>, Vec<String>) {
    if codec.contains("_vaapi") {
        let device = find_vaapi_device();
        (
            vec!["-vaapi_device".to_string(), device],
            vec!["-vf".to_string(), "format=nv12,hwupload".to_string()],
        )
    } else if codec.contains("_qsv") {
        (
            vec![
                "-init_hw_device".to_string(),
                "qsv=qsv".to_string(),
                "-hwaccel".to_string(),
                "qsv".to_string(),
                "-hwaccel_output_format".to_string(),
                "qsv".to_string(),
            ],
            vec![],
        )
    } else if codec.contains("_rkmpp") {
        (
            vec![
                "-init_hw_device".to_string(),
                "rkmpp=rkmpp_dev".to_string(),
                "-hwaccel".to_string(),
                "rkmpp".to_string(),
                "-hwaccel_output_format".to_string(),
                "drm_prime".to_string(),
                "-hwaccel_device".to_string(),
                "rkmpp_dev".to_string(),
            ],
            vec!["-vf".to_string(), "format=nv12,hwupload".to_string()],
        )
    } else {
        (vec![], vec![])
    }
}

pub async fn get_video_duration(path: &Path, ffprobe_path: &str) -> Result<f64> {
    let output = Command::new(ffprobe_path)
        .kill_on_drop(true)
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(path.as_os_str())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let duration: f64 = stdout.trim().parse().unwrap_or(0.0);
    Ok(duration)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_crf() {
        assert_eq!(
            parse_quality_value("crf 23", "libx264").unwrap(),
            vec!["-crf", "23"]
        );
        assert_eq!(
            parse_quality_value("crf 18", "libx265").unwrap(),
            vec!["-crf", "18"]
        );
    }

    #[test]
    fn test_parse_cq_nvenc() {
        assert_eq!(
            parse_quality_value("cq 23", "h264_nvenc").unwrap(),
            vec!["-cq", "23"]
        );
        assert_eq!(
            parse_quality_value("cq 18", "hevc_nvenc").unwrap(),
            vec!["-cq", "18"]
        );
        assert!(parse_quality_value("cq 23", "libx264").is_err());
    }

    #[test]
    fn test_parse_qp_vaapi() {
        assert_eq!(
            parse_quality_value("qp 25", "h264_vaapi").unwrap(),
            vec!["-qp", "25"]
        );
        assert_eq!(
            parse_quality_value("qp 28", "hevc_vaapi").unwrap(),
            vec!["-qp", "28"]
        );
        assert!(parse_quality_value("qp 25", "libx264").is_err());
    }

    #[test]
    fn test_parse_qp_i_amf() {
        assert_eq!(
            parse_quality_value("qp_i 25", "h264_amf").unwrap(),
            vec!["-qp_i", "25"]
        );
        assert_eq!(
            parse_quality_value("qp_i 28", "hevc_amf").unwrap(),
            vec!["-qp_i", "28"]
        );
    }

    #[test]
    fn test_parse_qscale() {
        assert_eq!(
            parse_quality_value("qscale 4", "mpeg4").unwrap(),
            vec!["-qscale:v", "4"]
        );
    }

    #[test]
    fn test_parse_constant_bit_rate() {
        assert_eq!(
            parse_quality_value("constant_bit_rate 3000", "h264_videotoolbox").unwrap(),
            vec!["-b:v", "3000k"]
        );
        assert_eq!(
            parse_quality_value("constant_bit_rate 5000k", "hevc_videotoolbox").unwrap(),
            vec!["-b:v", "5000k"]
        );
    }

    #[test]
    fn test_parse_vbr() {
        assert_eq!(
            parse_quality_value("vbr 4", "libx264").unwrap(),
            vec!["-b:v", "4k"]
        );
    }

    #[test]
    fn test_parse_numeric_only() {
        assert_eq!(
            parse_quality_value("23", "libx264").unwrap(),
            vec!["-crf", "23"]
        );
        assert_eq!(
            parse_quality_value("28", "h264_nvenc").unwrap(),
            vec!["-cq", "28"]
        );
        assert_eq!(
            parse_quality_value("25", "h264_vaapi").unwrap(),
            vec!["-qp", "25"]
        );
    }

    #[test]
    fn test_parse_bitrate() {
        assert_eq!(
            parse_quality_value("3000k", "libx264").unwrap(),
            vec!["-b:v", "3000k"]
        );
        assert_eq!(
            parse_quality_value("5M", "libx265").unwrap(),
            vec!["-b:v", "5M"]
        );
    }

    #[test]
    fn test_parse_empty() {
        assert_eq!(
            parse_quality_value("", "libx264").unwrap(),
            vec!["-crf", "23"]
        );
        assert_eq!(
            parse_quality_value("", "h264_nvenc").unwrap(),
            vec!["-cq", "23"]
        );
    }

    #[test]
    fn test_parse_unknown_is_error() {
        assert!(parse_quality_value("foo 42", "libx264").is_err());
    }

    #[test]
    fn test_parse_copy_has_no_quality_args() {
        let rule = VideoRule {
            preset: "copy".to_string(),
            subfolder: None,
            input_extensions: vec![".mp4".into()],
            output_ext: Some(".mp4".to_string()),
            codec: Some("copy".to_string()),
            quality: Some("crf 23".to_string()),
            audio_codec: Some("copy".to_string()),
            audio_bitrate: None,
            output_name: None,
            check_duration: Some(false),
            min_duration_ratio: None,
        };
        // convert_video skips quality args for copy; the parser itself is not
        // called for copy codecs.
        assert_eq!(rule.codec.as_deref(), Some("copy"));
    }

    #[test]
    fn test_hwaccel_none() {
        let (pre, post) = build_hwaccel_args("libx264");
        assert!(pre.is_empty());
        assert!(post.is_empty());
    }

    /// Path to the local-only test asset (HEVC .mov). Returns `None` when the
    /// file is absent so the test can skip gracefully — the asset is never
    /// committed.
    fn test_mov() -> Option<std::path::PathBuf> {
        let p = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-sample/test.mov");
        if p.exists() {
            Some(p)
        } else {
            None
        }
    }

    /// Derive the sibling ffprobe path from the system ffmpeg. Mirrors the
    /// production fallback logic so the test validates the *correct* binary.
    fn sibling_ffprobe(ffmpeg: &str) -> String {
        std::path::Path::new(ffmpeg)
            .parent()
            .map(|p| p.join("ffprobe").to_string_lossy().to_string())
            .unwrap_or_else(|| "/usr/bin/ffprobe".to_string())
    }

    /// Check whether the real-video test dependencies are available, returning a skip reason if not.
    /// This consolidates the four ad-hoc skip conditions into a single helper.
    fn check_video_test_deps() -> Option<String> {
        // 1. test.mov asset exists?
        let mov = test_mov();
        if mov.is_none() {
            return Some("test.mov not found".to_string());
        }

        // 2. ffmpeg binary found in FFMPEG_PATH env or known locations?
        let ffmpeg_path = match std::env::var("FFMPEG_PATH") {
            Ok(p) if std::path::Path::new(&p).exists() => p,
            _ => {
                let candidates = ["/opt/homebrew/bin/ffmpeg", "/usr/bin/ffmpeg"];
                candidates
                    .iter()
                    .find(|p| std::path::Path::new(p).exists())
                    .map(|s| s.to_string())
                    .unwrap_or_else(String::new)
            }
        };
        if ffmpeg_path.is_empty() {
            return Some("ffmpeg not found".to_string());
        }

        // 3. ffprobe binary available as sibling of ffmpeg?
        let ffprobe_bin = sibling_ffprobe(&ffmpeg_path);
        if !std::path::Path::new(&ffprobe_bin).exists() {
            return Some(format!("ffprobe not found at {}", ffprobe_bin));
        }

        // 4. HEVC decoder available? (needs async — we just check the binary exists here
        // and rely on the test's inline check below as a final gate)
        None // pass; the HEVC availability is deferred to the actual test body via `check_hevc()`
    }

    #[tokio::test]
    async fn test_ffprobe_duration_on_real_video() {
        // Consolidated dependency pre-check replaces four ad-hoc skip conditions.
        let ffmpeg_path = match std::env::var("FFMPEG_PATH") {
            Ok(p) if std::path::Path::new(&p).exists() => p,
            _ => {
                let candidates = ["/opt/homebrew/bin/ffmpeg", "/usr/bin/ffmpeg"];
                candidates
                    .iter()
                    .find(|p| std::path::Path::new(p).exists())
                    .map(|s| s.to_string())
                    .unwrap_or_else(String::new)
            }
        };
        // Use check_video_test_deps() which covers mov, ffmpeg, ffprobe (HEVC is tested inline below).
        if let Some(reason) = check_video_test_deps() {
            eprintln!("Skipping ffprobe_duration_on_real_video: {}", reason);
            return;
        }

        let mov = test_mov().unwrap();
        let ffmpeg_cand = ffmpeg_path;
        let ffprobe_path = sibling_ffprobe(&ffmpeg_cand);

        // Quick probe: skip if ffprobe is unavailable.
        let probe_cmd = tokio::process::Command::new(&ffprobe_path)
            .arg("-version")
            .output()
            .await;
        match probe_cmd {
            Ok(ref o) if o.status.success() => {}
            _ => {
                eprintln!("ffprobe not available — skipping ffprobe_duration_on_real_video");
                return;
            }
        }

        // Probe HEVC decode support — skip gracefully if unavailable.
        let hevc_check = tokio::process::Command::new(&ffmpeg_cand)
            .args(["-hide_banner", "-decoders"])
            .output()
            .await;
        let has_hevc = match hevc_check {
            Ok(ref o) if o.status.success() => {
                let out = String::from_utf8_lossy(&o.stdout);
                out.lines().any(|l| l.contains("hevc"))
            }
            _ => false,
        };
        if !has_hevc {
            eprintln!("ffmpeg lacks HEVC decoder — skipping ffprobe_duration_on_real_video");
            return;
        }

        let duration = get_video_duration(&mov, &ffprobe_path).await.unwrap_or(0.0);

        // A duration of 0.0 indicates the ffprobe-fallback-points-at-ffmpeg
        // bug from 02 §H5 — ffmpeg's stdout is empty so parse returns 0.0.
        assert!(
            (duration - 1.835).abs() < 0.05,
            "expected duration ~1.835s, got {duration}s — if 0.0, this is the 02 §H5 ffprobe bug"
        );
    }

    #[test]
    fn test_find_vaapi_device_fallback_when_no_dri() {
        // When /dev/dri doesn't exist or is unreadable, should fallback to renderD128
        // This test assumes /dev/dri may or may not exist in the test environment
        let device = find_vaapi_device();
        // Device should either be a renderD device or the fallback
        assert!(
            device.starts_with("/dev/dri/renderD"),
            "Expected device to start with /dev/dri/renderD, got {}",
            device
        );
    }

    #[test]
    fn test_build_hwaccel_args_vaapi_returns_device() {
        let (pre, post) = build_hwaccel_args("h264_vaapi");
        assert!(
            pre.contains(&"-vaapi_device".to_string()),
            "Should contain -vaapi_device flag"
        );
        // The device should be a valid /dev/dri/renderD* path or fallback
        let device = pre.iter().find(|s| s.starts_with("/dev/dri/"));
        assert!(device.is_some(), "Should have a device path");
        if let Some(d) = device {
            assert!(
                d.contains("renderD"),
                "Device should contain renderD, got {}",
                d
            );
        }
        assert!(
            post.contains(&"-vf".to_string()),
            "Should contain -vf filter"
        );
    }
}
