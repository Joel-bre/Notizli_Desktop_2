//! Which app the pairing links (`notizli-sh://`) open. Older Notizli recorders
//! register the same scheme, so this app claims it: at every start, and again
//! right before the pairing page opens.

use tauri::AppHandle;

#[cfg(target_os = "macos")]
pub fn claim(_app: &AppHandle) {
    // Not for development builds: the links would keep opening target/debug.
    if cfg!(debug_assertions) {
        return;
    }
    let Some(bundle) = std::env::current_exe().ok().as_deref().and_then(mac::bundle_of) else { return };
    mac::claim(&bundle, notizli_core::pairing::SCHEME);
}

#[cfg(not(target_os = "macos"))]
pub fn claim(app: &AppHandle) {
    use tauri_plugin_deep_link::DeepLinkExt;
    if let Err(e) = app.deep_link().register_all() {
        log::warn!("registering notizli-sh://: {e}");
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::path::{Path, PathBuf};

    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::{NSError, NSString, NSURL};

    /// `/Applications/Notizli.app` for `/Applications/Notizli.app/Contents/MacOS/Notizli`.
    pub fn bundle_of(exe: &Path) -> Option<PathBuf> {
        exe.ancestors().find(|p| p.extension().is_some_and(|e| e == "app")).map(Path::to_path_buf)
    }

    /// The app that opens links of `scheme` now.
    pub fn owner(scheme: &str) -> Option<PathBuf> {
        let url = NSURL::URLWithString(&NSString::from_str(&format!("{scheme}://pair")))?;
        let app = NSWorkspace::sharedWorkspace().URLForApplicationToOpenURL(&url)?;
        Some(PathBuf::from(app.path()?.to_string()))
    }

    pub fn claim(bundle: &Path, scheme: &str) {
        let before = owner(scheme);
        if before.as_deref() == Some(bundle) {
            return;
        }
        log::info!("pairing links opened {}: they open this app now", before.map_or("nothing".into(), |p| p.display().to_string()));
        let app = NSURL::fileURLWithPath(&NSString::from_str(&bundle.to_string_lossy()));
        let done = block2::RcBlock::new(|e: *mut NSError| {
            // SAFETY: null, or an error that lives for the call.
            if let Some(e) = unsafe { e.as_ref() } {
                log::warn!("claiming the pairing links: {}", e.localizedDescription());
            }
        });
        NSWorkspace::sharedWorkspace().setDefaultApplicationAtURL_toOpenURLsWithScheme_completionHandler(&app, &NSString::from_str(scheme), Some(&done));
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn finds_the_app_around_the_program() {
            assert_eq!(bundle_of(Path::new("/Applications/Notizli.app/Contents/MacOS/Notizli")), Some("/Applications/Notizli.app".into()));
            assert_eq!(bundle_of(Path::new("/x/target/debug/notizli")), None);
        }

        /// Changes this Mac: NOTIZLI_LINK_APP=/Applications/Notizli.app cargo test -p notizli links -- --ignored --nocapture
        #[test]
        #[ignore]
        fn claims_the_links_for_an_app() {
            let app = PathBuf::from(std::env::var("NOTIZLI_LINK_APP").unwrap());
            println!("before: {:?}", owner("notizli-sh"));
            claim(&app, "notizli-sh");
            std::thread::sleep(std::time::Duration::from_secs(3));
            println!("after: {:?}", owner("notizli-sh"));
            assert_eq!(owner("notizli-sh"), Some(app));
        }
    }
}
