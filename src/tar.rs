use anyhow::{bail, ensure, Context, Result};

fn parse_octal(field: &[u8]) -> Result<u64> {
    if let Some(&first) = field.first() {
        if first & 0x80 != 0 {
            let mut value = u64::from(first & 0x7f);
            for &byte in &field[1..] {
                value = value.checked_mul(256).context("tar size overflow")? | u64::from(byte);
            }
            return Ok(value);
        }
    }
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let text = std::str::from_utf8(&field[..end])
        .context("invalid tar octal field")?
        .trim();
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8).context("invalid tar octal number")
}

fn parse_str(field: &[u8]) -> Result<String> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    Ok(std::str::from_utf8(&field[..end])
        .context("invalid UTF-8 in tar header")?
        .to_owned())
}

fn verify_checksum(header: &[u8; 512]) -> Result<()> {
    let expected = parse_octal(&header[148..156])?;
    let mut unsigned_sum: u64 = 0;
    let mut signed_sum: i64 = 0;
    for (idx, &byte) in header.iter().enumerate() {
        let value = if (148..156).contains(&idx) {
            b' '
        } else {
            byte
        };
        unsigned_sum += u64::from(value);
        signed_sum += i64::from(value as i8);
    }
    ensure!(
        unsigned_sum == expected || (signed_sum >= 0 && signed_sum as u64 == expected),
        "invalid tar header checksum"
    );
    Ok(())
}

fn parse_pax_records(data: &[u8]) -> (Option<String>, Option<u64>) {
    let mut path = None;
    let mut size = None;
    let mut rest = data;
    while !rest.is_empty() {
        let Some(space) = rest.iter().position(|&b| b == b' ') else {
            break;
        };
        let Ok(len_str) = std::str::from_utf8(&rest[..space]) else {
            break;
        };
        let Ok(len) = len_str.parse::<usize>() else {
            break;
        };
        if len == 0 || len > rest.len() || len <= space + 1 {
            break;
        }
        let record = &rest[space + 1..len];
        let record = record.strip_suffix(b"\n").unwrap_or(record);
        if let Ok(entry) = std::str::from_utf8(record) {
            if let Some((key, value)) = entry.split_once('=') {
                match key {
                    "path" => path = Some(value.to_owned()),
                    "size" => {
                        size = value.parse::<u64>().ok();
                    }
                    _ => {}
                }
            }
        }
        rest = &rest[len..];
    }
    (path, size)
}

/// Extract exactly one bounded regular file from a tar stream (e.g. `podman cp CONTAINER:/file -`).
pub fn extract_single_file<'a>(
    archive: &'a [u8],
    expected_basename: &str,
    max_size: usize,
    require_non_empty: bool,
) -> Result<&'a [u8]> {
    let mut offset = 0usize;
    let mut pax_path: Option<String> = None;
    let mut pax_size: Option<u64> = None;
    let mut gnu_long_name: Option<String> = None;
    let mut extracted = None;

    while offset < archive.len() {
        ensure!(offset + 512 <= archive.len(), "truncated tar header");
        let header: &[u8; 512] = archive[offset..offset + 512].try_into().unwrap();
        offset += 512;

        if header.iter().all(|&b| b == 0) {
            continue;
        }
        verify_checksum(header)?;

        let typeflag = header[156];
        let raw_size = parse_octal(&header[124..136])?;
        let size_u64 = match typeflag {
            b'x' | b'g' | b'L' => raw_size,
            _ => pax_size.take().unwrap_or(raw_size),
        };
        let size = usize::try_from(size_u64).context("tar entry too large")?;
        let padded = size.checked_add(511).context("tar padding overflow")? & !511;
        ensure!(padded <= archive.len() - offset, "truncated tar entry");
        let data = &archive[offset..offset + size];
        offset += padded;

        match typeflag {
            b'x' => {
                let (p, s) = parse_pax_records(data);
                if p.is_some() {
                    pax_path = p;
                }
                if s.is_some() {
                    pax_size = s;
                }
            }
            b'g' => {}
            b'L' => {
                let end = data.iter().position(|&b| b == 0).unwrap_or(data.len());
                gnu_long_name = Some(
                    std::str::from_utf8(&data[..end])
                        .context("invalid UTF-8 in GNU long name")?
                        .to_owned(),
                );
            }
            b'0' | b'\0' => {
                ensure!(extracted.is_none(), "unexpected extra entry in tar archive");
                let name = if let Some(path) = pax_path.take() {
                    path
                } else if let Some(long) = gnu_long_name.take() {
                    long
                } else {
                    let base = parse_str(&header[0..100])?;
                    let is_ustar =
                        &header[257..263] == b"ustar\0" || &header[257..263] == b"ustar ";
                    let prefix = if is_ustar {
                        parse_str(&header[345..500])?
                    } else {
                        String::new()
                    };
                    if prefix.is_empty() {
                        base
                    } else {
                        format!("{prefix}/{base}")
                    }
                };
                let basename = name.rsplit('/').next().unwrap_or(&name);
                ensure!(
                    basename == expected_basename,
                    "unexpected tar entry name: {name}"
                );
                ensure!(
                    (!require_non_empty || size > 0) && size <= max_size,
                    "tar entry size out of bounds: {size}"
                );
                extracted = Some(data);
            }
            other => {
                bail!("unexpected non-regular tar entry type: {other}");
            }
        }
    }

    extracted.context("missing file in tar archive")
}
