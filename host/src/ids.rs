/// Fixed by the `key` in the Chromium manifest.
pub const CHROMIUM_EXTENSION_ID: &str = "jbjlpaglohbgoeoibjiajjnpkknmgnli";

// The Firefox id and the native host name are the browser's side of the link, not the app's
// name: changing them disconnects an extension that is already installed. They can move to
// Sluice names in one go once every browser has the new extension.
pub const FIREFOX_EXTENSION_ID: &str = "sdm@seamless.local";

pub const HOST_NAME: &str = "com.seamless.download_manager";
