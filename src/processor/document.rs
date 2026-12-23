use std::path::{Path, PathBuf};
use std::process::Stdio;

use anyhow::{bail, Result};
use log::warn;
use tokio::process::Command;

use crate::config::watch::DocumentRule;
use crate::health::server::ConversionRecord;
use crate::utils::path::get_base_name;

use super::disk::check_disk_space;
use super::namer::OutputNamer;
#[allow(clippy::too_many_arguments)]
pub async fn process_document(
    watcher_name: String,
    file_name: String,
    file_path: PathBuf,
    rule: &DocumentRule,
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
        deps.error_logger.log(&msg, &file_name, "document");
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
        "document",
        ext,
    ) {
        Ok(p) => p,
        Err(e) => {
            warn!(
                "generate_path failed for {}: {}; falling back",
                file_name, e
            );
            match OutputNamer::generate_with_counter(
                &output_folder_path,
                &base_name,
                "document",
                ext,
            ) {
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
        "document",
        || async move {
            convert_document(&input_path, &output_path, rule).await?;
            Ok(output_path.to_string_lossy().to_string())
        },
    )
    .await;
}

/// PDF engines a rule may name. The value is passed to pandoc as a program
/// name, so a free-form string would be an execution primitive.
const ALLOWED_PDF_ENGINES: &[&str] = &[
    "weasyprint",
    "wkhtmltopdf",
    "xelatex",
    "lualatex",
    "pdflatex",
    "tectonic",
    "typst",
    "prince",
    "context",
    "pdfroff",
    "pagedjs-cli",
];

/// Pandoc options that can execute code or read arbitrary host files. They are
/// rejected in watcher rules so a promoted override cannot turn a document
/// conversion into code execution or data exfiltration.
const FORBIDDEN_PANDOC_OPTIONS: &[&str] = &[
    "--lua-filter",
    "--filter",
    "--pdf-engine",
    "--pdf-engine-opt",
    "--include-in-header",
    "--include-before-body",
    "--include-after-body",
    "--metadata-file",
    "--defaults",
    "--data-dir",
    "--template",
    "--css",
];

fn validate_document_rule(rule: &DocumentRule) -> Result<()> {
    for (label, value) in [("css", &rule.css), ("template", &rule.template)] {
        if let Some(v) = value {
            let p = Path::new(v);
            if p.is_absolute() {
                bail!("document {} '{}' must be a relative path", label, v);
            }
            if p.components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            {
                bail!("document {} '{}' must not contain '..'", label, v);
            }
        }
    }

    if let Some(engine) = &rule.pdf_engine {
        if !ALLOWED_PDF_ENGINES.contains(&engine.as_str()) {
            bail!(
                "document pdf_engine '{}' is not allowed (allowed: {})",
                engine,
                ALLOWED_PDF_ENGINES.join(", ")
            );
        }
    }

    if let Some(options) = &rule.options {
        for opt in options {
            let flag = opt.split('=').next().unwrap_or(opt);
            let forbidden = FORBIDDEN_PANDOC_OPTIONS.contains(&flag)
                || matches!(flag, "-F" | "-H" | "-B" | "-A" | "-d");
            if forbidden {
                bail!("document option '{}' is not allowed", opt);
            }
        }
    }

    Ok(())
}

async fn convert_document(input: &Path, output: &Path, rule: &DocumentRule) -> Result<()> {
    validate_document_rule(rule)?;

    let mut cmd = Command::new("pandoc");
    cmd.kill_on_drop(true);

    cmd.arg(input.as_os_str());
    cmd.arg("-o");
    cmd.arg(output.as_os_str());

    if rule.toc.unwrap_or(false) {
        cmd.arg("--toc");
    }

    if let Some(depth) = rule.toc_depth {
        cmd.arg(format!("--toc-depth={}", depth));
    }

    if let Some(ref css) = rule.css {
        cmd.arg(format!("--css={}", css));
    }

    if let Some(ref tmpl) = rule.template {
        cmd.arg(format!("--template={}", tmpl));
    }

    if rule.standalone.unwrap_or(false) {
        cmd.arg("-s");
    }

    if let Some(ref meta) = rule.metadata {
        for m in meta {
            cmd.arg(format!("-M{}", m));
        }
    }

    if let Some(ref engine) = rule.pdf_engine {
        cmd.arg(format!("--pdf-engine={}", engine));
    }

    if let Some(ref extra) = rule.options {
        for opt in extra {
            cmd.arg(opt);
        }
    }

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let output_result = cmd.output().await?;

    if !output_result.status.success() {
        let stderr = String::from_utf8_lossy(&output_result.stderr);
        bail!("Pandoc failed: {}", stderr);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_rule() -> DocumentRule {
        DocumentRule {
            preset: "test".to_string(),
            subfolder: None,
            input_extensions: vec![".docx".into()],
            output_ext: None,
            toc: None,
            toc_depth: None,
            css: None,
            template: None,
            standalone: None,
            metadata: None,
            pdf_engine: None,
            options: None,
            output_name: None,
        }
    }

    #[test]
    fn document_rule_rejects_code_execution_options() {
        for opt in [
            "--lua-filter=/tmp/x.lua",
            "--filter=evil",
            "--pdf-engine=/bin/sh",
            "--pdf-engine-opt=--shell-escape",
            "--include-in-header=/etc/passwd",
            "--template=/etc/passwd",
            "--css=/etc/passwd",
        ] {
            let mut rule = base_rule();
            rule.options = Some(vec![opt.to_string()]);
            assert!(
                validate_document_rule(&rule).is_err(),
                "{opt} should be rejected"
            );
        }
        for opt in ["-F", "-H", "-B", "-A", "-d"] {
            let mut rule = base_rule();
            rule.options = Some(vec![opt.to_string()]);
            assert!(
                validate_document_rule(&rule).is_err(),
                "{opt} should be rejected"
            );
        }
    }

    #[test]
    fn document_rule_accepts_safe_options() {
        let mut rule = base_rule();
        rule.options = Some(vec![
            "--toc".to_string(),
            "-V geometry:margin=2cm".to_string(),
        ]);
        assert!(validate_document_rule(&rule).is_ok());
    }

    #[test]
    fn document_rule_rejects_untrusted_engine_and_paths() {
        let mut rule = base_rule();
        rule.pdf_engine = Some("/bin/sh".to_string());
        assert!(validate_document_rule(&rule).is_err());

        let mut rule = base_rule();
        rule.template = Some("/etc/passwd".to_string());
        assert!(validate_document_rule(&rule).is_err());

        let mut rule = base_rule();
        rule.css = Some("../outside.css".to_string());
        assert!(validate_document_rule(&rule).is_err());

        let mut rule = base_rule();
        rule.pdf_engine = Some("weasyprint".to_string());
        rule.template = Some("templates/report.html".to_string());
        assert!(validate_document_rule(&rule).is_ok());
    }
}
