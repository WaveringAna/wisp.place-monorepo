//! How verified blob bytes become the stored body of a file.
use std::{borrow::Cow, collections::HashMap};

use anyhow::{Result, bail};
use bytes::Bytes;
use wispplace_core::{blob, constants::MAX_BLOB_SIZE, redirects};
use wispplace_gzip::{GunzipError, gunzip, gunzipped_size};

use crate::{error::WriteError, manifest::FileInfo};

/// `_redirects` is parsed at request time, so its decoded body must fit the cap
/// the parser accepts.
pub fn logical_limit(path: &str) -> u64 {
    if redirects::is_redirects_file(path) {
        redirects::MAX_REDIRECT_FILE_BYTES as u64
    } else {
        MAX_BLOB_SIZE
    }
}

pub fn is_text_like(mime: Option<&str>, path: &str) -> bool {
    if let Some(
        "text/html"
        | "text/css"
        | "text/javascript"
        | "application/javascript"
        | "application/json"
        | "application/xml"
        | "image/svg+xml",
    ) = mime
    {
        return true;
    }
    let path = path.to_lowercase();
    path == "_redirects"
        || path.ends_with("/_redirects")
        || [".html", ".htm", ".css", ".js", ".json", ".xml", ".svg"]
            .iter()
            .any(|suffix| path.ends_with(suffix))
}

/// Whether a gzip file is stored as it is; others are stored decompressed.
pub fn stays_compressed(path: &str, mime: Option<&str>) -> bool {
    !redirects::is_redirects_file(path) && mime.is_some_and(blob::is_compressible_mime)
}

pub fn is_gzipped(data: &[u8]) -> bool {
    data.starts_with(&[0x1f, 0x8b])
}

fn looks_like_base64(data: &[u8]) -> bool {
    let mut count = 0;
    for byte in data {
        match byte {
            b'\n' | b'\r' | b' ' | b'\t' => {}
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' | b'=' => count += 1,
            _ => return false,
        }
    }
    !data.is_empty() && count % 4 == 0
}

/// `Buffer.from(text, 'base64')`: either alphabet, anything else skipped, and
/// the first `=` ends the data. Stored bodies depend on this leniency.
fn decode_base64(data: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(data.len() / 4 * 3 + 3);
    let (mut group, mut bits) = (0u32, 0);
    for byte in data {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        group = group << 6 | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            output.push((group >> bits) as u8);
        }
    }
    output
}

fn gunzip_error(error: GunzipError) -> anyhow::Error {
    match error {
        GunzipError::Limit { limit } => WriteError::DecompressionLimit {
            limit: limit as u64,
        }
        .into(),
        error => error.into(),
    }
}

pub fn decompress(data: &[u8], limit: u64) -> Result<Bytes> {
    gunzip(data, limit as usize)
        .map(Bytes::from)
        .map_err(gunzip_error)
}

/// A blob without its base64 wrapping, and the encoding its bytes really have.
pub struct Upload {
    pub content: Bytes,
    encoding: Option<String>,
    /// Set by [`Self::measure`] when it was small enough to keep.
    decoded: Option<Bytes>,
}

#[derive(Debug)]
pub struct Prepared {
    pub content: Bytes,
    pub encoding: Option<String>,
    /// Size of the decoded file, which quotas count.
    pub logical_size: u64,
    /// Decoded text of an HTML file, for the rewritten copy.
    pub html: Option<Bytes>,
}

/// Bytes [`unwrap`] holds at its peak, blob included. The size is the manifest's
/// claim, which bounds the download: longer bodies are refused, not kept.
pub fn download_size(file: &FileInfo) -> u64 {
    let size = file.size.max(0) as u64;
    if file.base64 {
        size + size / 4 * 3
    } else {
        size
    }
}

/// Undo upload encodings the manifest declares or the bytes betray.
pub fn unwrap(file: &FileInfo, blob: Bytes) -> Result<Upload> {
    let path = &file.path;
    let text_like = is_text_like(file.mime.as_deref(), path);
    let mut content = blob;
    // Base64 comes off before gzip detection: older uploads wrapped gzip in it.
    if file.base64 {
        content = decode_base64(&content).into();
    } else if text_like && looks_like_base64(&content) {
        tracing::warn!("Decoded base64 fallback for {path} (base64 flag missing)");
        content = decode_base64(&content).into();
    }

    let mut encoding = file
        .encoding
        .clone()
        .filter(|encoding| !encoding.is_empty());
    if file.is_gzip() && !is_gzipped(&content) {
        let decoded = looks_like_base64(&content).then(|| decode_base64(&content));
        let Some(decoded) = decoded.filter(|decoded| is_gzipped(decoded)) else {
            bail!("File {path} is marked gzip but does not contain valid gzip data");
        };
        tracing::warn!("Decoded base64+gzip fallback for {path}");
        content = decoded.into();
    } else if encoding.is_none() && text_like && is_gzipped(&content) {
        encoding = Some("gzip".into());
    }
    Ok(Upload {
        content,
        encoding,
        decoded: None,
    })
}

impl Upload {
    fn is_gzip(&self) -> bool {
        self.encoding.as_deref() == Some("gzip")
    }

    /// Whether storing the file needs its gzip body decoded in memory.
    fn needs_decoding(&self, file: &FileInfo) -> bool {
        self.is_gzip() && (file.is_html() || !stays_compressed(&file.path, file.mime.as_deref()))
    }

    /// The decoded size, within the file's limit. A decoded body that is needed
    /// and fits in `keep` bytes is kept. A larger one is only counted, so that
    /// memory can be reserved before [`Self::finish`] decodes it.
    pub fn measure(&mut self, file: &FileInfo, keep: u64) -> Result<u64> {
        let limit = logical_limit(&file.path);
        if !self.is_gzip() {
            let size = self.content.len() as u64;
            if size > limit {
                return Err(WriteError::FileLogicalSize {
                    path: file.path.clone(),
                    size,
                    limit,
                }
                .into());
            }
            return Ok(size);
        }
        if self.needs_decoding(file) {
            let keep = keep.min(limit);
            match gunzip(&self.content, keep as usize) {
                Ok(decoded) => {
                    let size = decoded.len() as u64;
                    self.decoded = Some(decoded.into());
                    return Ok(size);
                }
                Err(GunzipError::Limit { .. }) if keep < limit => {}
                Err(error) => return Err(gunzip_error(error)),
            }
        }
        gunzipped_size(&self.content, limit as usize).map_err(gunzip_error)
    }

    /// Bytes of further copies storing the file takes: its decoded body and,
    /// for HTML, a rewritten one of about the same size.
    pub fn copies(&self, file: &FileInfo, logical_size: u64) -> u64 {
        logical_size * (u64::from(self.needs_decoding(file)) + u64::from(file.is_html()))
    }

    pub fn finish(mut self, file: &FileInfo, logical_size: u64) -> Result<Prepared> {
        let decoded = match self.decoded.take() {
            None if self.needs_decoding(file) => Some(decompress(&self.content, logical_size)?),
            decoded => decoded,
        };
        let html = file
            .is_html()
            .then(|| decoded.as_ref().unwrap_or(&self.content).clone());
        let (content, encoding) = match decoded {
            Some(decoded) if !stays_compressed(&file.path, file.mime.as_deref()) => (decoded, None),
            _ => (self.content, self.encoding),
        };
        Ok(Prepared {
            content,
            encoding,
            logical_size,
            html,
        })
    }
}

/// Metadata of a shared body. It names the blob CID but no owner: any account
/// may reference the same content.
pub fn body_metadata(file: &FileInfo, prepared: &Prepared) -> HashMap<String, String> {
    let mut metadata = HashMap::from([
        ("base64".into(), file.base64.to_string()),
        ("uncompressedSize".into(), prepared.logical_size.to_string()),
        ("sourceCid".into(), file.cid.clone()),
    ]);
    if let Some(encoding) = &prepared.encoding {
        metadata.insert("encoding".into(), encoding.clone());
    }
    if let Some(mime) = file.mime.as_ref().filter(|mime| !mime.is_empty()) {
        metadata.insert("mimeType".into(), mime.clone());
    }
    metadata
}

pub fn rewritten_metadata(file: &FileInfo) -> HashMap<String, String> {
    HashMap::from([
        ("mimeType".into(), "text/html".into()),
        ("sourceCid".into(), file.cid.clone()),
        ("sourceDid".into(), file.owner.clone()),
    ])
}

/// The logical size recorded with a stored body, or `None` when the metadata
/// does not prove the body was made from this file as the manifest now reads it.
pub fn stored_logical_size(metadata: &HashMap<String, String>, file: &FileInfo) -> Option<u64> {
    let get = |key: &str| metadata.get(key).map(String::as_str);
    let expected =
        (file.is_gzip() && stays_compressed(&file.path, file.mime.as_deref())).then_some("gzip");
    let encoding = get("encoding");
    let sniffed_gzip = file.encoding.is_none()
        && encoding == Some("gzip")
        && is_text_like(file.mime.as_deref(), &file.path);
    if get("sourceCid") != Some(&file.cid)
        || get("mimeType") != file.mime.as_deref()
        || !(encoding == expected || sniffed_gzip)
        || get("base64") != Some(if file.base64 { "true" } else { "false" })
    {
        return None;
    }
    let size = get("uncompressedSize")?;
    let size: u64 = size
        .bytes()
        .all(|byte| byte.is_ascii_digit())
        .then(|| size.parse().ok())??;
    (size <= logical_limit(&file.path)).then_some(size)
}

/// The copy of an HTML file served under `/{did}/{rkey}/` on the shared host.
pub fn rewrite_html(html: &[u8], did: &str, rkey: &str) -> Result<Bytes> {
    let text: Cow<'_, str> = wispplace_core::html::decode_text(html);
    let base = wispplace_core::html::shared_base_path(did, rkey);
    let rewritten = wispplace_core::html::rewrite_html_paths(&text, &base)?;
    if rewritten.len() as u64 > MAX_BLOB_SIZE {
        bail!("Rewritten HTML exceeds the {MAX_BLOB_SIZE}-byte file limit");
    }
    Ok(rewritten.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prepare(file: &FileInfo, blob: Bytes) -> Result<Prepared> {
        let mut upload = unwrap(file, blob)?;
        let size = upload.measure(file, 100)?;
        upload.finish(file, size)
    }

    fn file(path: &str, mime: &str) -> FileInfo {
        FileInfo {
            path: path.into(),
            cid: "bafkcid".into(),
            owner: "did:plc:a".into(),
            size: 1,
            encoding: None,
            mime: Some(mime.into()),
            base64: false,
            key: String::new(),
        }
    }

    /// Outputs of Bun's `Buffer.from(text, 'base64')`.
    #[test]
    fn base64_is_as_lenient_as_bun() {
        for (text, expected) in [
            ("YWJjZA", &b"abcd"[..]),
            ("YWJjZ", b"abc"),
            ("YQ", b"a"),
            ("Y", b""),
            ("YQ==\n", b"a"),
            ("Y W\nJ j", b"abc"),
            ("YWJj!!ZGVm", b"abcdef"),
            ("YW\u{e9}Jj", b"abc"),
            ("YW-_", b"\x61\x6f\xbf"),
            ("YW+/", b"\x61\x6f\xbf"),
            ("YWJj====ZGVm", b"abc"),
            ("YQ=YQ==", b"a"),
            ("====", b""),
        ] {
            assert_eq!(decode_base64(text.as_bytes()), expected, "{text:?}");
        }
    }

    #[test]
    fn unflagged_base64_is_guessed_only_for_text() {
        let encoded = Bytes::from_static(b"Ym9keXt9");
        let style = prepare(&file("a.css", "text/css"), encoded.clone()).unwrap();
        assert_eq!(style.content, &b"body{}"[..]);
        let image = prepare(&file("a.png", "image/png"), encoded.clone()).unwrap();
        assert_eq!(image.content, encoded);
        assert_eq!(image.logical_size, 8);
        assert!(!looks_like_base64(b""));
        assert!(!looks_like_base64(b"abcde"));
        assert!(looks_like_base64(b" \n"));
    }

    #[test]
    fn a_false_gzip_claim_is_an_error() {
        let mut page = file("a.html", "text/html");
        page.encoding = Some("gzip".into());
        let error = prepare(&page, Bytes::from_static(b"<p>plain</p>")).unwrap_err();
        assert!(error.to_string().contains("is marked gzip"), "{error}");
    }

    #[test]
    fn limits_are_inclusive() {
        let limit = redirects::MAX_REDIRECT_FILE_BYTES;
        let rules = file("_redirects", "text/plain");
        assert!(prepare(&rules, vec![b'#'; limit].into()).is_ok());
        assert!(prepare(&rules, vec![b'#'; limit + 1].into()).is_err());
        assert_eq!(logical_limit("docs/_redirects"), MAX_BLOB_SIZE);
    }

    #[test]
    fn stored_sizes_are_trusted_only_for_the_same_reading() {
        let style = file("a.css", "text/css");
        let stored = |changes: &[(&str, Option<&str>)]| {
            let mut metadata: HashMap<String, String> = [
                ("sourceCid", "bafkcid"),
                ("mimeType", "text/css"),
                ("base64", "false"),
                ("uncompressedSize", "42"),
            ]
            .map(|(key, value)| (key.into(), value.into()))
            .into();
            for (key, value) in changes {
                match value {
                    Some(value) => metadata.insert(key.to_string(), value.to_string()),
                    None => metadata.remove(*key),
                };
            }
            metadata
        };
        assert_eq!(stored_logical_size(&stored(&[]), &style), Some(42));
        // Sniffed gzip of a text file the manifest calls plain.
        let gzip = stored(&[("encoding", Some("gzip"))]);
        assert_eq!(stored_logical_size(&gzip, &style), Some(42));
        // Bodies are shared, so a legacy owner does not matter.
        let owned = stored(&[("sourceDid", Some("did:plc:other"))]);
        assert_eq!(stored_logical_size(&owned, &style), Some(42));

        for change in [
            ("sourceCid", Some("other")),
            ("sourceCid", None),
            ("mimeType", None),
            ("base64", Some("true")),
            ("base64", None),
            ("encoding", Some("br")),
            ("uncompressedSize", None),
            ("uncompressedSize", Some("")),
            ("uncompressedSize", Some("+42")),
            ("uncompressedSize", Some("4 2")),
            ("uncompressedSize", Some("209715201")),
            ("uncompressedSize", Some("99999999999999999999999")),
        ] {
            assert_eq!(
                stored_logical_size(&stored(&[change]), &style),
                None,
                "{change:?}"
            );
        }

        let mut zipped = style.clone();
        zipped.encoding = Some("gzip".into());
        assert_eq!(stored_logical_size(&gzip, &zipped), Some(42));
        assert_eq!(stored_logical_size(&stored(&[]), &zipped), None);
        // Stored decompressed, whatever the manifest claims.
        let mut rules = file("_redirects", "text/css");
        rules.encoding = Some("gzip".into());
        assert_eq!(stored_logical_size(&stored(&[]), &rules), Some(42));
    }

    #[test]
    fn html_copies_drop_the_bom_and_repair_utf8() {
        let html = b"\xef\xbb\xbf<a href='/x'>\xff</a>";
        let copy = rewrite_html(html, "did:plc:a", "site").unwrap();
        assert_eq!(copy, "<a href='/did:plc:a/site/x'>\u{fffd}</a>".as_bytes());
    }

    #[test]
    fn copies_are_known_before_they_are_made() {
        let gzip = Bytes::from(wispplace_gzip::gzip(&[b' '; 1000]).unwrap());
        for (path, mime, blob, copies) in [
            ("a.png", "image/png", Bytes::from_static(&[1; 10]), 0),
            ("a.html", "text/html", Bytes::from_static(b"<p>"), 3),
            // Measured, stored as it is.
            ("a.css", "text/css", gzip.clone(), 0),
            // Decoded, and rewritten.
            ("a.html", "text/html", gzip.clone(), 2000),
            // Decoded to be stored.
            ("_redirects", "text/plain", gzip.clone(), 1000),
        ] {
            let file = file(path, mime);
            // Whether or not the decoded body was small enough to keep.
            for keep in [999, 1000] {
                let mut upload = unwrap(&file, blob.clone()).unwrap();
                let size = upload.measure(&file, keep).unwrap();
                assert_eq!(upload.copies(&file, size), copies, "{path}");
                let kept = copies >= 1000 && keep == 1000;
                assert_eq!(upload.decoded.is_some(), kept, "{path}");
                let prepared = upload.finish(&file, size).unwrap();
                assert_eq!(prepared.html.is_some(), file.is_html());
                assert_eq!(prepared.logical_size, size);
            }
        }
    }
}
