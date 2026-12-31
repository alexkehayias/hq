//! Minimal S3 PutObject client using AWS Signature Version 4.
//!
//! Snapshots need a single PUT, so the request is signed with `hmac`/`sha2`
//! and sent through `reqwest` instead of pulling in the AWS SDK.

use std::path::Path;

use anyhow::{Context, Result, bail};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

const SNAPSHOT_PREFIX: &str = "snapshots";

#[derive(Clone)]
pub struct S3Config {
    pub bucket: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub session_token: Option<String>,
}

impl std::fmt::Debug for S3Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("S3Config")
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &"<redacted>")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl S3Config {
    pub fn object_key(&self, timestamp: &str) -> String {
        format!("{SNAPSHOT_PREFIX}/snapshot-{timestamp}.tar.gz")
    }
}

pub async fn upload_file(
    config: &S3Config,
    file_path: &Path,
    key: &str,
    size_bytes: u64,
    payload_sha256: &str,
) -> Result<()> {
    let (url, host, canonical_uri) = request_target(config, key);
    upload_to_url(
        config,
        file_path,
        &url,
        &host,
        &canonical_uri,
        size_bytes,
        payload_sha256,
    )
    .await
}

async fn upload_to_url(
    config: &S3Config,
    file_path: &Path,
    url: &str,
    host: &str,
    canonical_uri: &str,
    size_bytes: u64,
    payload_sha256: &str,
) -> Result<()> {
    let now = jiff::Timestamp::now();
    let date = now.strftime("%Y%m%d").to_string();
    let amz_date = format!("{}Z", now.strftime("%Y%m%dT%H%M%S"));
    let authorization = sign_put(
        config,
        host,
        canonical_uri,
        &date,
        &amz_date,
        payload_sha256,
    );

    let file = tokio::fs::File::open(file_path)
        .await
        .with_context(|| format!("Failed to open snapshot archive {}", file_path.display()))?;

    let mut request = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("Failed to build HTTP client")?
        .put(url)
        .header(reqwest::header::CONTENT_TYPE, "application/gzip")
        .header(reqwest::header::CONTENT_LENGTH, size_bytes)
        .header("x-amz-content-sha256", payload_sha256)
        .header("x-amz-date", &amz_date)
        .header(reqwest::header::AUTHORIZATION, authorization)
        .body(reqwest::Body::from(file));
    if let Some(token) = &config.session_token {
        request = request.header("x-amz-security-token", token);
    }

    let response = request
        .send()
        .await
        .context("Failed to upload snapshot to S3")?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        bail!("S3 upload failed with HTTP {status}: {body}");
    }
    Ok(())
}

/// Returns `(url, host_header, canonical_uri)` for the object.
///
/// Buckets without dots use virtual-hosted addressing
/// (`<bucket>.s3.<region>.amazonaws.com/<key>`). Dotted bucket names fall back
/// to path-style (`s3.<region>.amazonaws.com/<bucket>/<key>`), because the TLS
/// certificate's `*.s3.<region>.amazonaws.com` wildcard only matches a single
/// label and rejects names like `example.com.s3.<region>.amazonaws.com`.
fn request_target(config: &S3Config, key: &str) -> (String, String, String) {
    let encoded_key = encode_key(key);
    if config.bucket.contains('.') {
        let host = format!("s3.{}.amazonaws.com", config.region);
        let canonical_uri = format!("/{}/{}", config.bucket, encoded_key);
        let url = format!("https://{host}{canonical_uri}");
        (url, host, canonical_uri)
    } else {
        let host = format!("{}.s3.{}.amazonaws.com", config.bucket, config.region);
        let canonical_uri = format!("/{}", encoded_key);
        let url = format!("https://{host}{canonical_uri}");
        (url, host, canonical_uri)
    }
}

fn encode_key(key: &str) -> String {
    key.split('/')
        .map(|segment| urlencoding::encode(segment).into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn sign_put(
    config: &S3Config,
    host: &str,
    canonical_uri: &str,
    date: &str,
    amz_date: &str,
    payload_sha256: &str,
) -> String {
    let mut headers = vec![
        ("host".to_string(), host.to_string()),
        (
            "x-amz-content-sha256".to_string(),
            payload_sha256.to_string(),
        ),
        ("x-amz-date".to_string(), amz_date.to_string()),
    ];
    if let Some(token) = &config.session_token {
        headers.push(("x-amz-security-token".to_string(), token.trim().to_string()));
    }
    headers.sort_by(|a, b| a.0.cmp(&b.0));

    let canonical_headers: String = headers
        .iter()
        .map(|(name, value)| format!("{name}:{value}\n"))
        .collect();
    let signed_headers = headers
        .iter()
        .map(|(name, _)| name.as_str())
        .collect::<Vec<_>>()
        .join(";");

    let canonical_request =
        format!("PUT\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{payload_sha256}");
    let scope = format!("{date}/{}/s3/aws4_request", config.region);
    let request_hash = hex(&Sha256::digest(canonical_request.as_bytes()));
    let string_to_sign = format!("AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{request_hash}");

    let secret = format!("AWS4{}", config.secret_access_key);
    let k_date = hmac(secret.as_bytes(), date.as_bytes());
    let k_region = hmac(&k_date, config.region.as_bytes());
    let k_service = hmac(&k_region, b"s3");
    let k_signing = hmac(&k_service, b"aws4_request");
    let signature = hex(&hmac(&k_signing, string_to_sign.as_bytes()));

    format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        config.access_key_id
    )
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts keys of any length");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> S3Config {
        S3Config {
            bucket: "my-bucket".to_string(),
            region: "us-east-1".to_string(),
            access_key_id: "AKIDEXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY".to_string(),
            session_token: None,
        }
    }

    #[test]
    fn builds_virtual_hosted_aws_target() {
        let (url, host, canonical_uri) =
            request_target(&config(), "snapshots/snapshot-20261220T090000Z.tar.gz");
        assert_eq!(host, "my-bucket.s3.us-east-1.amazonaws.com");
        assert_eq!(canonical_uri, "/snapshots/snapshot-20261220T090000Z.tar.gz");
        assert_eq!(url, format!("https://{host}{canonical_uri}"));
    }

    #[test]
    fn builds_path_style_target_for_dotted_bucket() {
        let mut config = config();
        config.bucket = "hq.example.com".to_string();
        config.region = "us-west-2".to_string();
        let (url, host, canonical_uri) =
            request_target(&config, "snapshots/snapshot-20261220T090000Z.tar.gz");
        assert_eq!(host, "s3.us-west-2.amazonaws.com");
        assert_eq!(
            canonical_uri,
            "/hq.example.com/snapshots/snapshot-20261220T090000Z.tar.gz"
        );
        assert_eq!(url, format!("https://{host}{canonical_uri}"));
    }

    #[tokio::test]
    async fn uploads_file_with_signed_request() {
        use mockito::{Matcher, Server};

        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("snapshot.tar.gz");
        std::fs::write(&file_path, b"archive-bytes").unwrap();

        let mut server = Server::new_async().await;
        let mock = server
            .mock("PUT", "/my-bucket/snapshots/snapshot.tar.gz")
            .match_header(
                "authorization",
                Matcher::Regex("^AWS4-HMAC-SHA256 .*".into()),
            )
            .match_header(
                "x-amz-content-sha256",
                Matcher::Regex("^[0-9a-f]{64}$".into()),
            )
            .match_header("content-type", "application/gzip")
            .with_status(200)
            .create_async()
            .await;

        let url = format!("{}/my-bucket/snapshots/snapshot.tar.gz", server.url());
        upload_to_url(
            &config(),
            &file_path,
            &url,
            "127.0.0.1",
            "/my-bucket/snapshots/snapshot.tar.gz",
            13,
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        )
        .await
        .unwrap();

        mock.assert_async().await;
    }

    #[test]
    fn signs_request_with_expected_scope_and_headers() {
        let auth = sign_put(
            &config(),
            "my-bucket.s3.us-east-1.amazonaws.com",
            "/snapshots/snapshot.tar.gz",
            "20130524",
            "20130524T000000Z",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        );
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;x-amz-content-sha256;x-amz-date, \
             Signature=ca56778fcd266cf7dbc0dc26cc0688a07fc753ae82089ae88ab74ea31420843c"
        );
    }

    #[test]
    fn signs_session_token_when_present() {
        let mut config = config();
        config.session_token = Some("token-value".to_string());
        let auth = sign_put(
            &config,
            "my-bucket.s3.us-east-1.amazonaws.com",
            "/snapshots/snapshot.tar.gz",
            "20130524",
            "20130524T000000Z",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        );
        assert!(
            auth.contains(
                "SignedHeaders=host;x-amz-content-sha256;x-amz-date;x-amz-security-token"
            )
        );
    }

    #[test]
    fn object_key_uses_snapshots_prefix() {
        assert_eq!(
            config().object_key("20261220T090000Z"),
            "snapshots/snapshot-20261220T090000Z.tar.gz"
        );
    }
}
