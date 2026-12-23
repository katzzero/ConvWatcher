use std::path::PathBuf;

use crate::config::global::InputFileAction;
use crate::config::watch::{AudioRule, CustomRule, DocumentRule, ImageRule, PdfRule, VideoRule};

#[derive(Clone)]
pub enum MatchedRule {
    Video(VideoRule),
    Image(ImageRule),
    Audio(AudioRule),
    Pdf(PdfRule),
    Document(DocumentRule),
    Custom(CustomRule),
    /// A completed `<group><n>…<end>` batch: all PDFs in sequence order (the
    /// End file last), merged into a single output.
    PdfMerge {
        rule: PdfRule,
        group: String,
        files: Vec<PathBuf>,
    },
}

#[derive(Clone)]
pub struct ConversionJob {
    pub watcher_name: String,
    pub file_name: String,
    pub file_path: PathBuf,
    pub matched_rule: MatchedRule,
    pub output_folder: String,
    pub watch_folder: String,
    pub input_file_action: InputFileAction,
    /// Extra inputs consumed together with `file_path` (merge batches). They
    /// are reserved while the job runs and released when it finishes.
    pub related_paths: Vec<PathBuf>,
}
