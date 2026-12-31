//! User-facing EN/ES strings for setup wizard, downloader, and authentication flows.

pub fn is_spanish(locale: &str) -> bool {
    locale
        .trim()
        .to_ascii_lowercase()
        .starts_with("es")
}

pub fn tr<'a>(locale: &str, en: &'a str, es: &'a str) -> &'a str {
    if is_spanish(locale) {
        es
    } else {
        en
    }
}
