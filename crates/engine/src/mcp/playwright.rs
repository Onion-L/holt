pub(super) const BROWSER_REPAIR: &str = "Playwright could not start its browser. Check that Chrome is installed and can start, or use Playwright’s browser_install tool with user approval, then retry.";

pub(super) fn browser_launch_failed(error: &str) -> bool {
    let message = error.to_ascii_lowercase();
    [
        "browsertype.launch",
        "executable doesn't exist",
        "browser is not installed",
        "browser_install",
        "failed to launch browser",
        "chromium distribution",
        "failed to launch the browser",
        "browser executable not found",
    ]
    .iter()
    .any(|marker| message.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_errors_have_fixed_guidance_and_navigation_errors_are_distinct() {
        for error in [
            "browserType.launchPersistentContext: PRIVATE",
            "Executable doesn't exist at PRIVATE",
            "Browser is not installed. PRIVATE",
        ] {
            assert!(browser_launch_failed(error), "{error}");
        }
        assert!(!browser_launch_failed("net::ERR_NAME_NOT_RESOLVED"));
    }
}
