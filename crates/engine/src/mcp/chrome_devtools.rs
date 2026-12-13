pub(super) const REPAIR: &str = "Chrome DevTools could not connect to or start Chrome. Check that Google Chrome is installed and can start, then retry.";

pub(super) fn launch_failed(error: &str) -> bool {
    let message = error.to_ascii_lowercase();
    [
        "chrome failed to start",
        "could not find chrome",
        "could not find google chrome",
        "could not find expected browser",
        "chrome not found",
        "browser not found",
        "no chrome installation",
        "browser executable not found",
        "executable doesn't exist",
        "failed to launch chrome",
        "unable to launch chrome",
        "failed to launch the browser",
        "failed to launch browser",
        "failed to connect to chrome",
        "could not connect to chrome",
        "failed to connect to the browser",
        "failed to connect to browser",
        "the browser is already running for",
        "browser was not found",
    ]
    .iter()
    .any(|marker| message.contains(marker))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_launch_errors_match_and_normal_tool_errors_stay_distinct() {
        for error in [
            "Could not find Chrome (ver. 131.0). PRIVATE",
            "Browser was not found at the configured executablePath (/path)",
            "Failed to connect to the browser. Make sure Chrome is installed.",
            "Failed to launch the browser process! chrome not found",
        ] {
            assert!(launch_failed(error), "{error}");
        }
        for other in [
            "net::ERR_NAME_NOT_RESOLVED",
            "Element not found in page",
            "Timeout waiting for selector",
        ] {
            assert!(!launch_failed(other), "{other}");
        }
    }
}
