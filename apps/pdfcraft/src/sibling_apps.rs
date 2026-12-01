//! Office documents opened from Explorer go to the Lyfe Studio app made for them.
//!
//! Lyfe PDF can show a Word, spreadsheet or presentation file only by converting it through
//! LibreOffice, which is slow, needs LibreOffice installed, and stalls while Windows waits for an
//! unreachable default printer. When the matching Lyfe Studio app is installed beside Lyfe PDF
//! (`…\Lyfe Studio\apps\<id>\<id>.exe`), a double-clicked or "Open with" file is handed to it
//! instead. Converting stays available from File ▸ Open, where making a PDF is the point.

use std::path::{Path, PathBuf};

/// Extensions (lower case) and the Lyfe Studio app that opens them natively.
const SIBLINGS: &[(&str, &[&str])] = &[
    ("lyfe-write", &["doc", "docx", "docm", "dot", "dotx", "dotm", "odt", "ott", "rtf"]),
    ("lyfe-sheets", &["xls", "xlsx", "xlsm", "xlt", "xltx", "xltm", "ods", "ots"]),
    ("lyfe-slides", &["ppt", "pptx", "pptm", "pot", "potx", "potm", "pps", "ppsx", "ppsm", "odp", "otp"]),
];

/// Older program names, for copies installed before the programs were renamed.
const OLD_NAMES: &[(&str, &str)] = &[("lyfe-write", "wordcraft"), ("lyfe-sheets", "gridcraft"), ("lyfe-slides", "deckcraft")];

/// The installed sibling app for `path`, if there is one.
fn sibling_for(path: &Path) -> Option<PathBuf> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let (id, _) = SIBLINGS.iter().find(|(_, exts)| exts.contains(&ext.as_str()))?;
    // This program lives in …\apps\lyfe-pdf\; the others are its neighbours.
    let apps = std::env::current_exe().ok()?.parent()?.parent()?.to_path_buf();
    let dir = apps.join(id);
    let old = OLD_NAMES.iter().find(|(new, _)| new == id).map(|(_, old)| *old);
    std::iter::once(*id).chain(old).map(|stem| dir.join(format!("{stem}.exe"))).find(|exe| exe.is_file())
}

/// Hand each Office document in `files` to its Lyfe Studio app. Returns the files still for
/// Lyfe PDF to open (PDFs, images, and Office documents whose app isn't installed).
pub fn hand_off(files: Vec<String>) -> Vec<String> {
    files
        .into_iter()
        .filter(|file| {
            let path = Path::new(file);
            let Some(exe) = sibling_for(path) else { return true };
            if !path.is_file() {
                return true;
            }
            match std::process::Command::new(&exe).arg(path).current_dir(exe.parent().unwrap_or(Path::new("."))).spawn() {
                Ok(_) => {
                    log::info!("opened {} in {}", path.display(), exe.display());
                    false
                }
                Err(e) => {
                    log::warn!("couldn't start {}: {e}; converting {} instead", exe.display(), path.display());
                    true
                }
            }
        })
        .collect()
}
