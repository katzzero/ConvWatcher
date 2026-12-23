use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{bail, Result};
use log::warn;
use tokio::process::Command;

use crate::config::watch::{PdfMode, PdfQuality, PdfRule};
use crate::health::server::ConversionRecord;
use crate::utils::path::get_base_name;

use super::disk::check_disk_space;
use super::namer::OutputNamer;
#[allow(clippy::too_many_arguments)]
pub async fn process_pdf(
    watcher_name: String,
    file_name: String,
    file_path: PathBuf,
    rule: &PdfRule,
    output_folder: &str,
    watch_folder: &str,
    deps: &crate::processor::context::ProcessorDeps,
    input_file_action: crate::config::global::InputFileAction,
) {
    if check_disk_space(output_folder, watch_folder, &deps.disk_config).await {
        let msg = format!(
            "Disk space low — pausing conversion of {} until space is freed",
            file_name
        );
        warn!("{}", msg);
        deps.error_logger.log(&msg, &file_name, "pdf");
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
        .unwrap_or(".pdf")
        .trim_start_matches('.');
    let output_path = match OutputNamer::generate_path(
        &output_folder_path,
        &base_name,
        rule.output_name
            .as_deref()
            .unwrap_or("{base}_converted.{ext}"),
        "pdf",
        ext,
    ) {
        Ok(p) => p,
        Err(e) => {
            warn!(
                "generate_path failed for {}: {}; falling back",
                file_name, e
            );
            match OutputNamer::generate_with_counter(&output_folder_path, &base_name, "pdf", ext) {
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
    super::runner::run_conversion(
        deps,
        watcher_name,
        file_name,
        file_path,
        &output_path_for_cleanup,
        input_file_action,
        &[],
        "pdf",
        || async move {
            dispatch_pdf_mode(&input_path, &output_path, rule).await?;
            Ok(output_path.to_string_lossy().to_string())
        },
    )
    .await;
}

/// Merge a completed `<group><n>…<end>` batch into a single PDF.
///
/// The files arrive in sequence order (the End file last). The End file is the
/// primary input; the others are consumed together by the runner.
#[allow(clippy::too_many_arguments)]
pub async fn process_pdf_merge(
    watcher_name: String,
    file_name: String,
    file_path: PathBuf,
    rule: &PdfRule,
    group: &str,
    files: &[PathBuf],
    output_folder: &str,
    watch_folder: &str,
    deps: &crate::processor::context::ProcessorDeps,
    input_file_action: crate::config::global::InputFileAction,
) {
    if check_disk_space(output_folder, watch_folder, &deps.disk_config).await {
        let msg = format!(
            "Disk space low — pausing merge of {} until space is freed",
            file_name
        );
        warn!("{}", msg);
        deps.error_logger.log(&msg, &file_name, "pdf_merge");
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
    let ext = rule
        .output_ext
        .as_deref()
        .unwrap_or(".pdf")
        .trim_start_matches('.');
    let output_path = match OutputNamer::generate_path(
        &output_folder_path,
        group,
        rule.output_name.as_deref().unwrap_or("{base}_merged.{ext}"),
        "pdf",
        ext,
    ) {
        Ok(p) => p,
        Err(e) => {
            warn!(
                "generate_path failed for merge batch '{}': {}; aborting",
                group, e
            );
            return;
        }
    };

    let merge_files: Vec<PathBuf> = files.to_vec();
    let extra_inputs: Vec<PathBuf> = merge_files
        .iter()
        .filter(|p| **p != file_path)
        .cloned()
        .collect();
    let output_path_for_cleanup = output_path.clone();
    super::runner::run_conversion(
        deps,
        watcher_name,
        file_name,
        file_path,
        &output_path_for_cleanup,
        input_file_action,
        &extra_inputs,
        "pdf_merge",
        move || async move {
            merge_pdf_files(&merge_files, &output_path).await?;
            Ok(output_path.to_string_lossy().to_string())
        },
    )
    .await;
}

async fn merge_pdf_files(files: &[PathBuf], output: &Path) -> Result<()> {
    if files.is_empty() {
        bail!("PDF merge batch has no input files");
    }

    let mut cmd = Command::new("qpdf");
    cmd.kill_on_drop(true);
    cmd.arg("--empty").arg("--pages");
    for file in files {
        cmd.arg(file.as_os_str());
    }
    cmd.arg("--").arg(output.as_os_str());
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let output_result = cmd.output().await?;

    if !output_result.status.success() {
        let stderr = String::from_utf8_lossy(&output_result.stderr);
        bail!("qpdf merge failed: {}", stderr);
    }
    Ok(())
}

async fn dispatch_pdf_mode(input: &Path, output: &Path, rule: &PdfRule) -> Result<()> {
    let mode = rule.mode.as_ref().unwrap_or(&PdfMode::Compress);
    match mode {
        PdfMode::Compress => compress_pdf(input, output, rule.quality.as_ref()).await,
        PdfMode::PdfA => convert_to_pdfa(input, output, &rule.pdfa_version).await,
        PdfMode::ExtractText => extract_text(input, output).await,
        PdfMode::ExtractImages => extract_images(input, output, rule.resolution).await,
        PdfMode::ImageToPdf => images_to_pdf(input, output).await,
        PdfMode::PdfToImages => pdf_to_images(input, output, rule.resolution).await,
        PdfMode::Merge => merge_pdfs(input, output).await,
        PdfMode::Linearize => linearize_pdf(input, output).await,
        PdfMode::Encrypt => encrypt_pdf(input, output, &rule.password).await,
        PdfMode::Decrypt => decrypt_pdf(input, output, &rule.password).await,
        PdfMode::Analyze => analyze_pdf(input, output).await,
    }
}

async fn compress_pdf(input: &Path, output: &Path, quality: Option<&PdfQuality>) -> Result<()> {
    let setting = match quality {
        Some(PdfQuality::Screen) => "/screen",
        Some(PdfQuality::Ebook) => "/ebook",
        Some(PdfQuality::Printer) => "/printer",
        Some(PdfQuality::Prepress) => "/prepress",
        _ => "/default",
    };

    let output_result = Command::new("gs")
        .kill_on_drop(true)
        .args(["-sDEVICE=pdfwrite", "-dCompatibilityLevel=1.4"])
        .arg(format!("-dPDFSETTINGS={}", setting))
        .args(["-dNOPAUSE", "-dQUIET", "-dBATCH"])
        .arg(format!("-sOutputFile={}", output.display()))
        .arg(input.as_os_str())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output_result.status.success() {
        let stderr = String::from_utf8_lossy(&output_result.stderr);
        bail!("Ghostscript failed: {}", stderr);
    }
    Ok(())
}

fn pdfa_version(version: &Option<String>) -> &'static str {
    let normalized = version.as_deref().unwrap_or("2b").to_lowercase();
    match normalized.as_str() {
        "1b" | "1" => "1",
        "2b" | "2" => "2",
        "3b" | "3" => "3",
        "4" => "4",
        _ => "2",
    }
}

async fn convert_to_pdfa(input: &Path, output: &Path, version: &Option<String>) -> Result<()> {
    let pdfa = pdfa_version(version);

    let output_result = Command::new("gs")
        .kill_on_drop(true)
        .args(["-sDEVICE=pdfwrite", &format!("-dPDFA={}", pdfa)])
        .args([
            "-dPDFACompatibilityPolicy=1",
            "-dNOPAUSE",
            "-dQUIET",
            "-dBATCH",
        ])
        .arg(format!("-sOutputFile={}", output.display()))
        .arg(input.as_os_str())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output_result.status.success() {
        let stderr = String::from_utf8_lossy(&output_result.stderr);
        bail!("Ghostscript PDF/A failed: {}", stderr);
    }
    Ok(())
}

async fn extract_text(input: &Path, output: &Path) -> Result<()> {
    let output_result = Command::new("pdftotext")
        .kill_on_drop(true)
        .arg(input.as_os_str())
        .arg(output.as_os_str())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output_result.status.success() {
        let stderr = String::from_utf8_lossy(&output_result.stderr);
        bail!("pdftotext failed: {}", stderr);
    }
    Ok(())
}

async fn extract_images(input: &Path, output: &Path, resolution: Option<u32>) -> Result<()> {
    let dpi = resolution.unwrap_or(300);
    let prefix = output.with_extension("");

    let output_result = Command::new("pdfimages")
        .kill_on_drop(true)
        .arg("-png")
        .arg("-r")
        .arg(dpi.to_string())
        .arg(input.as_os_str())
        .arg(prefix.as_os_str())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output_result.status.success() {
        let stderr = String::from_utf8_lossy(&output_result.stderr);
        bail!("pdfimages failed: {}", stderr);
    }
    Ok(())
}

async fn images_to_pdf(input: &Path, output: &Path) -> Result<()> {
    let output_result = Command::new("img2pdf")
        .kill_on_drop(true)
        .arg(input.as_os_str())
        .arg("-o")
        .arg(output.as_os_str())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output_result.status.success() {
        let stderr = String::from_utf8_lossy(&output_result.stderr);
        bail!("img2pdf failed: {}", stderr);
    }
    Ok(())
}

async fn linearize_pdf(input: &Path, output: &Path) -> Result<()> {
    let output_result = Command::new("qpdf")
        .kill_on_drop(true)
        .arg("--linearize")
        .arg(input.as_os_str())
        .arg(output.as_os_str())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output_result.status.success() {
        let stderr = String::from_utf8_lossy(&output_result.stderr);
        bail!("qpdf linearize failed: {}", stderr);
    }
    Ok(())
}

/// Temporary file with the owner-only permissions, removed on drop (including
/// error and cancellation paths). Used to keep PDF passwords out of argv,
/// where any local user could read them via `ps` or `/proc/<pid>/cmdline`.
struct SecretFile(std::path::PathBuf);

impl std::ops::Deref for SecretFile {
    type Target = std::path::Path;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Drop for SecretFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn write_secret_file(contents: &str) -> Result<SecretFile> {
    use std::io::Write;

    let path = std::env::temp_dir().join(format!(
        "cw-qpdf-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&path)?;
    file.write_all(contents.as_bytes())?;
    file.flush()?;
    Ok(SecretFile(path))
}

fn reject_multiline_password(pw: &str) -> Result<()> {
    if pw.contains('\n') || pw.contains('\r') {
        bail!("PDF password must not contain newlines");
    }
    Ok(())
}

async fn encrypt_pdf(input: &Path, output: &Path, password: &Option<String>) -> Result<()> {
    let pw = password
        .as_deref()
        .filter(|p| !p.is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("PDF encrypt requires a non-empty `password` in the rule")
        })?;
    reject_multiline_password(pw)?;

    // qpdf expands `@file` line by line as command-line arguments, so the
    // passwords never appear in the process list.
    let secret = write_secret_file(&format!("{}\n{}\n256\n", pw, pw))?;

    let output_result = Command::new("qpdf")
        .kill_on_drop(true)
        .arg("--encrypt")
        .arg(format!("@{}", secret.display()))
        .arg("--")
        .arg(input.as_os_str())
        .arg(output.as_os_str())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output_result.status.success() {
        let stderr = String::from_utf8_lossy(&output_result.stderr);
        bail!("qpdf encrypt failed: {}", stderr);
    }
    Ok(())
}

async fn decrypt_pdf(input: &Path, output: &Path, password: &Option<String>) -> Result<()> {
    let mut cmd = Command::new("qpdf");
    cmd.kill_on_drop(true);
    cmd.arg("--decrypt");
    let mut _secret: Option<SecretFile> = None;
    if let Some(pw) = password.as_deref().filter(|p| !p.is_empty()) {
        reject_multiline_password(pw)?;
        let file = write_secret_file(&format!("{}\n", pw))?;
        cmd.arg(format!("--password-file={}", file.display()));
        _secret = Some(file);
    }
    cmd.arg(input.as_os_str())
        .arg(output.as_os_str())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output_result = cmd.output().await?;

    if !output_result.status.success() {
        let stderr = String::from_utf8_lossy(&output_result.stderr);
        bail!("qpdf decrypt failed: {}", stderr);
    }
    Ok(())
}

async fn merge_pdfs(_input_dir: &Path, _output: &Path) -> Result<()> {
    // Batch merges are handled by the monitor's `<group><n>…<end>` protocol,
    // which builds a single job with every file. Reaching this stub means the
    // rule did not go through a `->merge/` subfolder.
    bail!(
        "PDF merge requires the batch protocol: place files named \
         <group><n>[-...]<End>.pdf in a ->merge/ subfolder"
    )
}

async fn pdf_to_images(input: &Path, output: &Path, resolution: Option<u32>) -> Result<()> {
    let dpi = resolution.unwrap_or(150);
    let prefix = output.with_extension("");

    let output_result = Command::new("pdftoppm")
        .kill_on_drop(true)
        .arg("-png")
        .arg("-r")
        .arg(dpi.to_string())
        .arg(input.as_os_str())
        .arg(prefix.as_os_str())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output_result.status.success() {
        let stderr = String::from_utf8_lossy(&output_result.stderr);
        bail!("pdftoppm failed: {}", stderr);
    }
    Ok(())
}

async fn analyze_pdf(input: &Path, output: &Path) -> Result<()> {
    let output_result = Command::new("pdfinfo")
        .kill_on_drop(true)
        .arg(input.as_os_str())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;

    if !output_result.status.success() {
        let stderr = String::from_utf8_lossy(&output_result.stderr);
        bail!("pdfinfo failed: {}", stderr);
    }

    // Persist the report: otherwise the runner would report `done` for an
    // empty file and the input would be consumed for nothing.
    std::fs::write(output, &output_result.stdout)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::pdfa_version;

    #[test]
    fn pdfa_versions_are_case_insensitive() {
        assert_eq!(pdfa_version(&Some("1B".into())), "1");
        assert_eq!(pdfa_version(&Some("2b".into())), "2");
        assert_eq!(pdfa_version(&Some("3B".into())), "3");
        assert_eq!(pdfa_version(&Some("4".into())), "4");
        assert_eq!(pdfa_version(&None), "2");
    }
}
