//! The one address a desktop hands the server to download from: the MP4 of a
//! GIF that was picked in the search, which only ever finds GIPHY's.
//!
//! The server stands in the person's own network, or in a hosting provider's,
//! and what it downloads it sends to a chat of the asker's choice. An address
//! taken as it comes would let a stolen device key read the pages of routers
//! and of the provider's metadata service.

/// Whether the server downloads the GIF at `address`.
pub(super) fn may_download(address: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(address) else {
        return false;
    };
    let giphy = url
        .host_str()
        .is_some_and(|host| host == "giphy.com" || host.ends_with(".giphy.com"));
    giphy
        && url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
}

#[cfg(test)]
mod tests {
    use super::may_download;

    #[test]
    fn only_giphys_own_pictures_are_downloaded() {
        for address in [
            "https://media.giphy.com/media/fixture/giphy.mp4",
            "https://media4.giphy.com/media/v1.fixture/200.mp4?cid=1&rid=giphy.mp4",
            "https://i.giphy.com/fixture.mp4",
        ] {
            assert!(may_download(address), "{address}");
        }
        for address in [
            "http://media.giphy.com/a.mp4",
            "http://169.254.169.254/latest/meta-data/",
            "https://127.0.0.1/a.mp4",
            "https://[::1]/a.mp4",
            "https://router.local/a.mp4",
            "https://media.giphy.com.example.org/a.mp4",
            "https://notgiphy.com/a.mp4",
            "https://media.giphy.com@example.org/a.mp4",
            "https://user@media.giphy.com/a.mp4",
            "https://media.giphy.com:8443/a.mp4",
            "https://example.org/https://media.giphy.com/a.mp4",
            "file:///etc/passwd",
            "",
        ] {
            assert!(!may_download(address), "{address}");
        }
    }
}
