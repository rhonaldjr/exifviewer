//! Copying a photo's metadata to the clipboard.

use super::{SnapInfoApp, count_of};
use crate::metadata;
use eframe::egui::Context;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CopyAs {
    /// Grouped text, like `snapinfo --print`.
    Text,
    /// JSON, like `snapinfo --json` and Export JSON.
    Json,
}

impl SnapInfoApp {
    /// Copy all metadata of photo `idx` and confirm in the status bar.
    pub(super) fn copy_metadata(&mut self, ctx: &Context, idx: usize, how: CopyAs) {
        let Some(photo) = self.photos.get(idx) else {
            return;
        };
        let Some(md) = &photo.metadata else {
            self.warn("Metadata for this photo is still loading. Try again in a moment.");
            return;
        };
        let text = match how {
            CopyAs::Text => metadata::to_text(&photo.path, md),
            CopyAs::Json => {
                match serde_json::to_string_pretty(&metadata::to_json_value(&photo.path, md)) {
                    Ok(json) => json,
                    Err(e) => {
                        self.warn(format!("Could not copy the metadata: {e}"));
                        return;
                    }
                }
            }
        };
        let msg = format!(
            "Copied {} of {} to the clipboard{}.",
            count_of(md.entries.len() as u64, "tag"),
            photo.name,
            if how == CopyAs::Json { " as JSON" } else { "" }
        );
        ctx.copy_text(text);
        self.info(msg);
    }
}
