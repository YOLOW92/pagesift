//! Shared 1.8 Mesh, 1.9 Compute, and 2.0 Runtime forwarding helpers for CLI, MCP, and bindings.

use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use pagesift_api::{ApiError, Engine};
use pagesift_engine::Scraper;
use serde_json::{Map, Value};

/// Execute a 1.8 Mesh operation on the default tenant.
pub async fn mesh(scraper: &Scraper, request: Value) -> Result<Value, ApiError> {
    mesh_for_tenant(scraper, None, request).await
}

/// Execute a 1.8 Mesh operation scoped to an optional tenant identifier.
pub async fn mesh_for_tenant(
    scraper: &Scraper,
    tenant: Option<&str>,
    request: Value,
) -> Result<Value, ApiError> {
    <Scraper as Engine>::mesh(scraper, tenant, request).await
}

/// Execute a 1.9 Compute operation on the default tenant.
pub async fn compute(scraper: &Scraper, request: Value) -> Result<Value, ApiError> {
    compute_for_tenant(scraper, None, request).await
}

/// Execute a 1.9 Compute operation scoped to an optional tenant identifier.
pub async fn compute_for_tenant(
    scraper: &Scraper,
    tenant: Option<&str>,
    request: Value,
) -> Result<Value, ApiError> {
    <Scraper as Engine>::compute(scraper, tenant, request).await
}

/// Execute a 2.0 Runtime operation on the default tenant.
pub async fn runtime(scraper: &Scraper, request: Value) -> Result<Value, ApiError> {
    runtime_for_tenant(scraper, None, request).await
}

/// Execute a 2.0 Runtime operation scoped to an optional tenant identifier.
pub async fn runtime_for_tenant(
    scraper: &Scraper,
    tenant: Option<&str>,
    request: Value,
) -> Result<Value, ApiError> {
    <Scraper as Engine>::runtime(scraper, tenant, request).await
}

/// [策略] CLI 原始 JSON 请求（文件或 stdin）读取上限 64 MiB，防止超大文件或管道触发 OOM。
pub const MAX_CLI_JSON_REQUEST_BYTES: usize = 64 * 1024 * 1024;

/// Read at most `max_bytes` from `reader`, returning an error immediately if the stream
/// produces more than `max_bytes` bytes (preventing unbounded memory growth on large files or FIFOs).
pub fn read_bounded(reader: impl Read, max_bytes: usize, label: &str) -> Result<Vec<u8>> {
    let limit = (max_bytes as u64).saturating_add(1);
    let mut buf = Vec::new();
    reader
        .take(limit)
        .read_to_end(&mut buf)
        .with_context(|| format!("reading {label}"))?;
    if buf.len() > max_bytes {
        bail!("{label} exceeds maximum allowed size of {max_bytes} bytes");
    }
    Ok(buf)
}

/// Read a file with a strict byte ceiling (safe against oversized files and FIFO/device inputs).
pub fn read_file_bounded(path: &Path, max_bytes: usize) -> Result<Vec<u8>> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("opening input file {}", path.display()))?;
    read_bounded(file, max_bytes, &format!("input file {}", path.display()))
}

/// Read UTF-8 text from `reader` with a strict byte ceiling.
pub fn read_bounded_string(reader: impl Read, max_bytes: usize, label: &str) -> Result<String> {
    let bytes = read_bounded(reader, max_bytes, label)?;
    String::from_utf8(bytes).with_context(|| format!("{label} is not valid UTF-8"))
}

/// Load an optional JSON object request from `--file <path|->`, `--input-json <json>`,
/// or a positional `raw` argument (`"-"` for stdin or inline JSON text).
pub fn load_request_object(
    file: Option<&Path>,
    input_json: Option<&str>,
    positional: Option<&str>,
) -> Result<Map<String, Value>> {
    let sources = usize::from(file.is_some())
        + usize::from(input_json.is_some())
        + usize::from(positional.is_some());
    if sources > 1 {
        bail!("provide at most one raw JSON source (--file, --input-json, or positional payload)");
    }

    let raw_text = if let Some(path) = file {
        if path.as_os_str() == "-" {
            read_stdin_to_string()?
        } else {
            let bytes = read_file_bounded(path, MAX_CLI_JSON_REQUEST_BYTES)?;
            String::from_utf8(bytes).with_context(|| {
                format!("JSON request file {} is not valid UTF-8", path.display())
            })?
        }
    } else if let Some(inline) = input_json {
        if inline.len() > MAX_CLI_JSON_REQUEST_BYTES {
            bail!(
                "inline JSON payload exceeds maximum allowed size of {MAX_CLI_JSON_REQUEST_BYTES} bytes"
            );
        }
        inline.to_owned()
    } else if let Some(pos) = positional {
        if pos == "-" {
            read_stdin_to_string()?
        } else {
            if pos.len() > MAX_CLI_JSON_REQUEST_BYTES {
                bail!(
                    "positional JSON payload exceeds maximum allowed size of {MAX_CLI_JSON_REQUEST_BYTES} bytes"
                );
            }
            pos.to_owned()
        }
    } else {
        return Ok(Map::new());
    };

    parse_json_object(&raw_text)
}

/// Parse a JSON string and require the root value to be a JSON object.
pub fn parse_json_object(raw: &str) -> Result<Map<String, Value>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Map::new());
    }
    let val: Value =
        serde_json::from_str(trimmed).context("parsing request JSON payload as object")?;
    match val {
        Value::Object(map) => Ok(map),
        _ => bail!("request JSON payload must be a JSON object"),
    }
}

/// Parse a CLI numeric string and strictly reject `NaN` / `Infinity` / non-finite values.
pub fn parse_finite_f64(flag: &str, raw: &str) -> Result<f64> {
    let trimmed = raw.trim();
    let parsed: f64 = trimmed
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid numeric value for {flag}: {raw:?}"))?;
    if !parsed.is_finite() {
        bail!("invalid non-finite number for {flag}: {raw:?} (NaN and Infinity are not allowed)");
    }
    Ok(parsed)
}

fn read_stdin_to_string() -> Result<String> {
    read_bounded_string(
        std::io::stdin().lock(),
        MAX_CLI_JSON_REQUEST_BYTES,
        "stdin JSON request",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_finite_f64_accepts_signed_numbers_and_rejects_nan_inf() {
        assert_eq!(parse_finite_f64("--base", "100.0").unwrap(), 100.0);
        assert_eq!(parse_finite_f64("--base", "-42.5").unwrap(), -42.5);
        assert!(parse_finite_f64("--curr", "NaN").is_err());
        assert!(parse_finite_f64("--curr", "inf").is_err());
        assert!(parse_finite_f64("--curr", "-Infinity").is_err());
        assert!(parse_finite_f64("--curr", "abc").is_err());
    }

    #[test]
    fn load_request_object_handles_inline_file_and_conflicts() {
        let m = load_request_object(None, Some(r#"{"action":"link_discover"}"#), None).unwrap();
        assert_eq!(m["action"], "link_discover");

        let empty = load_request_object(None, None, None).unwrap();
        assert!(empty.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("req.json");
        std::fs::write(&path, r#"{"action":"tasks"}"#).unwrap();
        let from_file = load_request_object(Some(&path), None, None).unwrap();
        assert_eq!(from_file["action"], "tasks");

        assert!(load_request_object(Some(&path), Some("{}"), None).is_err());
        assert!(parse_json_object("[1,2,3]").is_err());
    }

    #[test]
    fn read_bounded_enforces_cap_on_stream_and_file() {
        let exact = read_bounded(&b"abcd"[..], 4, "stream").unwrap();
        assert_eq!(exact, b"abcd");

        let err = read_bounded(&b"abcde"[..], 4, "stream").unwrap_err();
        assert!(
            err.to_string().contains("exceeds maximum allowed size"),
            "{err}"
        );

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.bin");
        std::fs::write(&path, vec![b'x'; 128]).unwrap();
        assert_eq!(read_file_bounded(&path, 128).unwrap().len(), 128);
        let file_err = read_file_bounded(&path, 64).unwrap_err();
        assert!(
            file_err
                .to_string()
                .contains("exceeds maximum allowed size"),
            "{file_err}"
        );
    }
}
