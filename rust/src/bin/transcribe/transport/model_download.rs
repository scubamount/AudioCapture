//! Model acquisition is a public, bodyless GET. It never uses an audio endpoint or its credentials.
use super::{Handle, TransportError, error, query_status, request_timeouts, wide, windows_error};
use crate::model_pack::{PACK_BYTES, PACK_HOST, PACK_PATH};
use audio_capture::voice_models::PACK_ASSETS;
use std::io::Write;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};
use windows_sys::Win32::Networking::WinHttp::*;

type Location = (String, String);

fn https_location(location: &str, allowed_hosts: &[&str]) -> Result<Location, TransportError> {
    if let Some((host, path)) = location
        .strip_prefix("https://")
        .and_then(|s| s.split_once('/'))
        && allowed_hosts.contains(&host)
        && !path.is_empty()
        && !path.starts_with(['/', '?'])
        && !path.contains(['\\', '#'])
        && path.bytes().all(|b| b.is_ascii_graphic())
    {
        return Ok((host.into(), format!("/{path}")));
    }
    Err(error("Unrecognized model download destination", false))
}

fn asset_location(location: &str) -> Result<Location, TransportError> {
    https_location(
        location,
        &[
            "release-assets.githubusercontent.com",
            "objects.githubusercontent.com",
        ],
    )
}

fn voice_location(location: &str) -> Result<Location, TransportError> {
    https_location(
        location,
        &[
            // Bodyless file downloads use the CDN/LFS bridge, not the authenticated Xet API.
            // https://huggingface.co/docs/hub/models-downloading#downloading-behind-a-proxy-or-firewall
            "us.aws.cdn.hf.co",
            "us.gcp.cdn.hf.co",
            "cdn-lfs-us-1.hf.co",
            "cdn-lfs-eu-1.hf.co",
            "cas-bridge.xethub.hf.co",
        ],
    )
}

fn redirect(
    request: &Handle,
    location_for: fn(&str) -> Result<Location, TransportError>,
) -> Result<Location, TransportError> {
    let mut location = vec![0u16; 16_384];
    let mut bytes = (location.len() * 2) as u32;
    if unsafe {
        WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_LOCATION,
            null(),
            location.as_mut_ptr().cast(),
            &mut bytes,
            null_mut(),
        )
    } == 0
    {
        return Err(windows_error("Cannot read model redirect", false));
    }
    let location = String::from_utf16(&location[..bytes as usize / 2])
        .map_err(|_| error("Invalid model redirect", false))?;
    location_for(location.trim_end_matches('\0'))
}

pub(crate) fn download_model(output: &mut impl Write) -> Result<(), TransportError> {
    download(
        (PACK_HOST.into(), PACK_PATH.into()),
        PACK_BYTES,
        "Whisper model ZIP",
        asset_location,
        output,
    )
}

pub(crate) fn download_voice_model(
    filename: &str,
    output: &mut impl Write,
) -> Result<(), TransportError> {
    // Receive an asset selector, never a caller-supplied URL, byte limit or model manifest.
    let asset = PACK_ASSETS
        .iter()
        .find(|asset| asset.filename == filename)
        .ok_or_else(|| error("Unknown pinned People model", false))?;
    download(
        https_location(asset.url, &["huggingface.co"])?,
        asset.bytes,
        asset.filename,
        voice_location,
        output,
    )
}

fn download(
    (mut host, mut path): Location,
    expected_bytes: u64,
    name: &str,
    location_for: fn(&str) -> Result<Location, TransportError>,
    output: &mut impl Write,
) -> Result<(), TransportError> {
    // A stalled connection fails through WinHTTP's per-operation timeouts. The overall limit
    // only ends a transfer that keeps trickling: it allows at least 64 KiB/s, so the 170 MB
    // English pack still completes on a slow link (measured here at 0.24–0.49 MB/s).
    let budget = Duration::from_secs((expected_bytes / 65_536).max(600));
    let deadline = Some(Instant::now() + budget);
    let limit = |handle: &Handle| {
        request_timeouts(handle, deadline, false).map_err(|error| {
            if deadline.is_some_and(|at| Instant::now() >= at) {
                self::error(
                    format!("Downloading {name} exceeded its time limit. Check the connection, then retry."),
                    false,
                )
            } else {
                error
            }
        })
    };
    let session = Handle::new(
        unsafe {
            WinHttpOpen(
                wide("AudioCapture model setup").as_ptr(),
                WINHTTP_ACCESS_TYPE_NO_PROXY,
                null(),
                null(),
                0,
            )
        },
        "Cannot initialize model download",
    )?;
    limit(&session)?;
    for _ in 0..3 {
        let connection = Handle::new(
            unsafe { WinHttpConnect(session.0, wide(&host).as_ptr(), 443, 0) },
            "Cannot connect to model host",
        )?;
        let request = Handle::new(
            unsafe {
                WinHttpOpenRequest(
                    connection.0,
                    wide("GET").as_ptr(),
                    wide(&path).as_ptr(),
                    null(),
                    null(),
                    null(),
                    // Preserve the percent escapes in CDN-signed object paths and queries.
                    WINHTTP_FLAG_SECURE
                        | WINHTTP_FLAG_ESCAPE_DISABLE
                        | WINHTTP_FLAG_ESCAPE_DISABLE_QUERY,
                )
            },
            "Cannot create model request",
        )?;
        let disabled =
            WINHTTP_DISABLE_AUTHENTICATION | WINHTTP_DISABLE_COOKIES | WINHTTP_DISABLE_REDIRECTS;
        if unsafe {
            WinHttpSetOption(
                request.0,
                WINHTTP_OPTION_DISABLE_FEATURE,
                (&disabled as *const u32).cast(),
                size_of::<u32>() as u32,
            )
        } == 0
        {
            return Err(windows_error("Cannot isolate the model request", false));
        }
        limit(&request)?;
        if unsafe { WinHttpSendRequest(request.0, null(), 0, null(), 0, 0, 0) } == 0
            || unsafe { WinHttpReceiveResponse(request.0, null_mut()) } == 0
        {
            return Err(windows_error(&format!("Cannot retrieve {name}"), false));
        }
        match query_status(&request)? {
            301 | 302 | 303 | 307 | 308 => {
                (host, path) = redirect(&request, location_for)?;
            }
            200 => {
                let mut buffer = vec![0u8; 64 * 1024];
                let mut total = 0u64;
                loop {
                    limit(&request)?;
                    let mut count = 0;
                    if unsafe {
                        WinHttpReadData(
                            request.0,
                            buffer.as_mut_ptr().cast(),
                            buffer.len() as u32,
                            &mut count,
                        )
                    } == 0
                    {
                        return Err(windows_error(&format!("Cannot read {name}"), false));
                    }
                    if count == 0 {
                        break;
                    }
                    total += u64::from(count);
                    if total > expected_bytes {
                        return Err(error(format!("{name} exceeds its published size"), false));
                    }
                    output
                        .write_all(&buffer[..count as usize])
                        .map_err(|err| error(format!("Cannot save {name}: {err}"), false))?;
                }
                return if total == expected_bytes {
                    Ok(())
                } else {
                    Err(error(
                        format!("Incomplete {name} (received {total} of {expected_bytes} bytes)"),
                        false,
                    ))
                };
            }
            status => {
                return Err(error(
                    format!("Host for {name} returned HTTP {status}"),
                    false,
                ));
            }
        }
    }
    Err(error("Too many model download redirects", false))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_https_release_asset_hosts_can_receive_the_public_get() {
        assert!(
            asset_location("https://release-assets.githubusercontent.com/download?id=1").is_ok()
        );
        let asset = "https://objects.githubusercontent.com/file";
        assert!(asset_location(asset).is_ok());
        assert!(asset_location(&asset.replacen("://", "://user@", 1)).is_err());
        for url in [
            "http://release-assets.githubusercontent.com/file",
            "https://example.invalid/file",
            "https://objects.githubusercontent.com.example.invalid/file",
            "https://objects.githubusercontent.com/",
            "file:///model.zip",
        ] {
            assert!(asset_location(url).is_err());
        }
    }

    #[test]
    fn signed_voice_redirects_preserve_the_query_without_crossing_host_lists() {
        let signed = "/xet-bridge-us/object?Policy=a%2Fb%3D&Signature=A-B_C~D";
        let url = format!("https://us.aws.cdn.hf.co{signed}");
        let (host, path) = voice_location(&url).unwrap();
        assert_eq!(host, "us.aws.cdn.hf.co");
        assert_eq!(path, signed);
        assert!(asset_location(&url).is_err());
        for url in [
            "https://us.aws.cdn.hf.co.example.invalid/model",
            "https://user@us.gcp.cdn.hf.co/model",
            "http://cdn-lfs-us-1.hf.co/model",
            "https://release-assets.githubusercontent.com/model",
            "https://us.aws.cdn.hf.co/model\r\nX-Bad:1",
        ] {
            assert!(voice_location(url).is_err());
        }
    }
}
