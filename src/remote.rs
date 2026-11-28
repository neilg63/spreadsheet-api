//! Fetching a spreadsheet from an address someone typed: which address to fetch for a
//! share link, which hosts may be reached, and what the file that comes back is called.

use std::net::{IpAddr, SocketAddr};

use reqwest::Url;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// The address to download for a link as it is shared. A link to a web spreadsheet opens
/// the application, not the file: these are turned into the service's own download
/// address. Any other link is fetched as it is.
///
/// - Google Sheets: `/spreadsheets/d/{id}/edit…` becomes `/spreadsheets/d/{id}/export?format=xlsx`
/// - a personal OneDrive share (`1drv.ms/x/c/{account}/{token}`): the file on the account's content host
/// - SharePoint, and other OneDrive links: `download=1` is added
/// - Dropbox: `dl=0` becomes `dl=1`
/// - Nextcloud and ownCloud public shares: `/s/{token}` becomes `/s/{token}/download`
pub fn download_address(shared: &Url) -> Url {
    let host = shared.host_str().unwrap_or_default().to_ascii_lowercase();
    let segments: Vec<&str> = shared.path_segments().map(|s| s.filter(|part| !part.is_empty()).collect()).unwrap_or_default();
    let mut address = shared.clone();
    address.set_fragment(None);

    if host == "docs.google.com" && segments.first() == Some(&"spreadsheets") {
        // /spreadsheets/d/{id}/..., or /spreadsheets/u/0/d/{id}/... when signed in to several accounts
        if let Some(id) = segments.iter().position(|part| *part == "d").and_then(|at| segments.get(at + 1)) {
            // published to the web: those have their own addresses, which already give a file
            if *id != "e" {
                address.set_path(&format!("/spreadsheets/d/{id}/export"));
                address.set_query(Some("format=xlsx"));
            }
        }
        return address;
    }
    // a personal OneDrive share: 1drv.ms/x/c/{account}/{token}, or what that redirects
    // to, onedrive.live.com/:x:/g/personal/{account}/{token}. The page itself turns away
    // anything but a browser; the file is served from the account's content host.
    let personal = match (host.as_str(), segments.as_slice()) {
        ("1drv.ms", [_, "c", account, token]) => Some((account, token)),
        ("onedrive.live.com", [_, "g", "personal", account, token]) => Some((account, token)),
        _ => None,
    };
    if let Some((account, token)) = personal {
        let mut file = Url::parse("https://my.microsoftpersonalcontent.com/").expect("a fixed address");
        file.set_path(&format!("/personal/{}/_layouts/15/download.aspx", account.to_ascii_lowercase()));
        file.query_pairs_mut().append_pair("share", token);
        return file;
    }
    if host.ends_with(".sharepoint.com") || host == "onedrive.live.com" {
        let kept: Vec<(String, String)> = shared.query_pairs().filter(|(key, _)| key != "download").map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
        address.query_pairs_mut().clear().extend_pairs(kept).append_pair("download", "1");
        return address;
    }
    if host == "www.dropbox.com" || host == "dropbox.com" {
        let kept: Vec<(String, String)> = shared.query_pairs().filter(|(key, _)| key != "dl").map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
        address.query_pairs_mut().clear().extend_pairs(kept).append_pair("dl", "1");
        return address;
    }
    // a public share of Nextcloud or ownCloud, on whatever host: .../s/{token}
    let share = segments.len() >= 2 && segments[segments.len() - 2] == "s" && segments[segments.len() - 1].chars().all(|c| c.is_ascii_alphanumeric());
    if share {
        address.set_path(&format!("{}/download", shared.path().trim_end_matches('/')));
    }
    address
}

/// Whether an address is out on the internet: not this machine, a private network, a
/// link-local or carrier range, or anything else that is not routed publicly.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            !(v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_broadcast()
                || v4.is_multicast()
                || v4.is_documentation()
                || a == 0
                || (a == 100 && (64..128).contains(&b)) // carrier-grade NAT
                || (a == 198 && (b == 18 || b == 19)) // benchmarking
                || a >= 240)
        }
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => is_public(IpAddr::V4(v4)),
            None => {
                let first = v6.segments()[0];
                !(v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || (first & 0xfe00) == 0xfc00 // unique local
                    || (first & 0xffc0) == 0xfe80 // link-local
                    || first == 0x2001 && v6.segments()[1] == 0x0db8) // documentation
            }
        },
    }
}

/// Whether a host written into an address may be fetched from a public site: a name,
/// which is checked again when it is looked up, or a public address.
pub fn host_is_public(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => {
            let name = name.trim_end_matches('.').to_ascii_lowercase();
            !(name == "localhost" || name.ends_with(".localhost") || name.ends_with(".local") || name.ends_with(".internal"))
        }
        Some(url::Host::Ipv4(ip)) => is_public(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => is_public(IpAddr::V6(ip)),
        None => false,
    }
}

/// Looks names up as usual and drops every address that is not public, so that a name
/// pointing into a private network connects nowhere, at the first request or after a
/// redirect, and whatever it pointed at when it was first checked.
pub struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0)).await?.filter(|addr| is_public(addr.ip())).collect();
            if found.is_empty() {
                return Err("the host has no public address".into());
            }
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

/// The file name a `Content-Disposition` header gives, if it gives one: the extended
/// form (`filename*=UTF-8''Members%202026.xlsx`) before the plain one.
pub fn disposition_filename(header: &str) -> Option<String> {
    let parameter = |wanted: &str| {
        header.split(';').map(str::trim).find_map(|part| {
            let (key, value) = part.split_once('=')?;
            key.trim().eq_ignore_ascii_case(wanted).then(|| value.trim().to_string())
        })
    };
    let extended = parameter("filename*").and_then(|value| {
        let encoded = value.splitn(3, '\'').nth(2)?.to_string();
        Some(percent_decoded(&encoded))
    });
    let name = extended.or_else(|| parameter("filename").map(|value| value.trim_matches('"').to_string()))?;
    // only ever a name: no directories
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default().trim().to_string();
    (!name.is_empty()).then_some(name)
}

fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = (bytes[i] == b'%').then(|| text.get(i + 1..i + 3)).flatten().and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match hex {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The file extension a content type stands for, for a download with no name.
pub fn extension_of(content_type: &str) -> Option<&'static str> {
    match content_type.split(';').next().unwrap_or_default().trim().to_ascii_lowercase().as_str() {
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => Some("xlsx"),
        "application/vnd.oasis.opendocument.spreadsheet" => Some("ods"),
        "application/vnd.ms-excel" => Some("xls"),
        "application/vnd.ms-excel.sheet.macroenabled.12" => Some("xlsm"),
        "application/vnd.ms-excel.sheet.binary.macroenabled.12" => Some("xlsb"),
        "text/csv" | "application/csv" => Some("csv"),
        "text/tab-separated-values" => Some("tsv"),
        _ => None,
    }
}

/// Whether what came back is a web page: by its declared type, or by how it starts.
pub fn is_web_page(content_type: Option<&str>, start: &[u8]) -> bool {
    if content_type.is_some_and(|t| t.trim().to_ascii_lowercase().starts_with("text/html")) {
        return true;
    }
    let text = String::from_utf8_lossy(&start[..start.len().min(512)]).trim_start_matches('\u{feff}').trim_start().to_ascii_lowercase();
    text.starts_with("<!doctype html") || text.starts_with("<html")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewritten(link: &str) -> String {
        download_address(&Url::parse(link).unwrap()).to_string()
    }

    #[test]
    fn share_links_become_download_addresses() {
        let sheet = "https://docs.google.com/spreadsheets/d/1AbC-d_9/export?format=xlsx";
        assert_eq!(rewritten("https://docs.google.com/spreadsheets/d/1AbC-d_9/edit?usp=sharing"), sheet);
        assert_eq!(rewritten("https://docs.google.com/spreadsheets/d/1AbC-d_9/edit#gid=1234"), sheet);
        assert_eq!(rewritten("https://docs.google.com/spreadsheets/u/0/d/1AbC-d_9/"), sheet);
        // published to the web: already a file
        let published = "https://docs.google.com/spreadsheets/d/e/2PACX-1v/pub?output=csv";
        assert_eq!(rewritten(published), published);

        let personal = "https://my.microsoftpersonalcontent.com/personal/21e98cdc9d095f7d/_layouts/15/download.aspx?share=IQB9Xw_kF-A";
        assert_eq!(rewritten("https://1drv.ms/x/c/21e98cdc9d095f7d/IQB9Xw_kF-A?e=2CSjAH"), personal);
        assert_eq!(rewritten("https://onedrive.live.com/:x:/g/personal/21E98CDC9D095F7D/IQB9Xw_kF-A?resid=21E98CDC9D095F7D!391539&e=2CSjAH"), personal);
        assert_eq!(rewritten("https://acme.sharepoint.com/:x:/g/personal/a/EaBc?e=xyz"), "https://acme.sharepoint.com/:x:/g/personal/a/EaBc?e=xyz&download=1");
        assert_eq!(rewritten("https://www.dropbox.com/scl/fi/abc/stock.xlsx?rlkey=k&dl=0"), "https://www.dropbox.com/scl/fi/abc/stock.xlsx?rlkey=k&dl=1");
        assert_eq!(rewritten("https://cloud.example.org/s/Ab3dEf9hIj"), "https://cloud.example.org/s/Ab3dEf9hIj/download");
        assert_eq!(rewritten("https://cloud.example.org/index.php/s/Ab3dEf9hIj/"), "https://cloud.example.org/index.php/s/Ab3dEf9hIj/download");

        // a file somewhere is left alone
        let file = "https://example.org/data/prices-2026.ods?v=2";
        assert_eq!(rewritten(file), file);
    }

    #[test]
    fn only_addresses_out_on_the_internet_are_public() {
        for private in ["127.0.0.1", "10.1.2.3", "172.16.0.9", "192.168.1.1", "169.254.169.254", "100.64.0.1", "0.0.0.0", "::1", "fc00::1", "fe80::1", "::ffff:10.0.0.1"] {
            assert!(!is_public(private.parse().unwrap()), "{private}");
        }
        for public in ["8.8.8.8", "142.250.180.14", "2a00:1450:4009:81f::200e"] {
            assert!(is_public(public.parse().unwrap()), "{public}");
        }
        assert!(!host_is_public(&Url::parse("http://localhost:3000/a.csv").unwrap()));
        assert!(!host_is_public(&Url::parse("http://[::1]/a.csv").unwrap()));
        assert!(!host_is_public(&Url::parse("http://192.168.0.5/a.csv").unwrap()));
        assert!(host_is_public(&Url::parse("https://example.org/a.csv").unwrap()));
    }

    #[test]
    fn a_download_is_named_by_its_headers() {
        assert_eq!(disposition_filename("attachment; filename=\"Members 2026.xlsx\"").as_deref(), Some("Members 2026.xlsx"));
        assert_eq!(disposition_filename("attachment; filename=\"x.xlsx\"; filename*=UTF-8''Caf%C3%A9%202026.xlsx").as_deref(), Some("Café 2026.xlsx"));
        assert_eq!(disposition_filename("attachment; filename=\"../../etc/passwd.csv\"").as_deref(), Some("passwd.csv"));
        assert_eq!(disposition_filename("inline"), None);
        assert_eq!(extension_of("text/csv; charset=utf-8"), Some("csv"));
        assert_eq!(extension_of("application/vnd.oasis.opendocument.spreadsheet"), Some("ods"));
        assert_eq!(extension_of("text/html"), None);
    }

    #[test]
    fn a_sign_in_page_is_told_from_a_spreadsheet() {
        assert!(is_web_page(Some("text/html; charset=utf-8"), b""));
        assert!(is_web_page(None, b"\n  <!DOCTYPE html><html>"));
        assert!(!is_web_page(Some("text/csv"), b"id,name\n1,a\n"));
        assert!(!is_web_page(None, b"PK\x03\x04"));
    }
}
