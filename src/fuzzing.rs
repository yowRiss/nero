//! Entry points for the fuzz targets in `fuzz/`.
//!
//! Every function takes arbitrary input and panics when a property is broken.
//! `cargo test` runs them on the seeds and on every past finding, so a fixed
//! finding stays fixed without a fuzzer.

use crate::framing::FramingScanner;
use crate::http_util::normalize_path;

/// The request parser of the fast path.
pub fn request(input: &[u8]) {
    crate::fast::check_request(input);
}

/// The upstream response parser of the fast path. The first byte selects the
/// request method.
pub fn response(input: &[u8]) {
    let Some((mode, received)) = input.split_first() else {
        return;
    };
    crate::fast_proxy::check_response(received, mode & 1 == 1);
}

/// The message boundary scanner. The first byte selects the size of the reads.
pub fn framing(input: &[u8]) {
    let Some((step, input)) = input.split_first() else {
        return;
    };
    let step = usize::from(*step).max(1);

    let connection = |step: usize| {
        let mut scanner = FramingScanner::new(64);
        for part in input.chunks(step) {
            let used = scanner.feed(part);
            assert!(used == part.len() || scanner.is_lost());
        }
        assert!(!scanner.is_lost() || scanner.ambiguous_from().is_some());
        (scanner.heads(), scanner.ambiguous_from(), scanner.is_lost())
    };
    assert_eq!(connection(step), connection(input.len().max(1)));

    let body = |step: usize| {
        let mut scanner = FramingScanner::for_chunked_body(64);
        let (mut data, mut used) = (Vec::new(), 0);
        for part in input.chunks(step) {
            used += scanner.feed_with(part, |chunk| data.extend_from_slice(chunk));
            if scanner.body_done() || scanner.is_lost() {
                break;
            }
        }
        (scanner.body_done(), scanner.is_lost(), data, used)
    };
    let (done, lost, data, used) = body(step);
    let whole = body(input.len().max(1));
    assert_eq!((done, lost, &data), (whole.0, whole.1, &whole.2));
    // After an error the exact position does not matter.
    if !lost {
        assert_eq!(used, whole.3);
    }
    if done {
        assert_eq!(decode_chunked(&input[..used]), Some(data));
    }
}

/// A second, simple implementation to compare with: strict RFC 9112 §7.1.
fn decode_chunked(mut input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let line = |input: &mut &[u8]| {
        let end = input.windows(2).position(|pair| pair == b"\r\n")?;
        let line = input[..end].to_vec();
        *input = &input[end + 2..];
        Some(line)
    };
    loop {
        let size = line(&mut input)?;
        let size = String::from_utf8_lossy(size.split(|&b| b == b';').next()?).into_owned();
        let size = usize::from_str_radix(size.trim_ascii(), 16).ok()?;
        if size == 0 {
            break;
        }
        out.extend_from_slice(input.get(..size)?);
        input = input[size..].strip_prefix(b"\r\n")?;
    }
    while !line(&mut input)?.is_empty() {}
    input.is_empty().then_some(out)
}

/// Path normalization for routing, access rules, and file access.
pub fn path(input: &[u8]) {
    let Ok(raw) = std::str::from_utf8(input) else {
        return;
    };
    let Ok(path) = normalize_path(raw) else {
        return;
    };
    assert!(raw.starts_with('/') && path.starts_with('/'));
    assert!(!path.contains("//") && !path.contains('\0'));
    assert!(!path
        .split('/')
        .any(|segment| segment == "." || segment == ".."));
    // Below a root it can only name something inside.
    assert!(std::path::Path::new(&path[1..])
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_))));
    // Normalizing is stable, and decodes exactly once.
    assert_eq!(normalize_path(&path.replace('%', "%25")), Ok(path));
}

#[cfg(test)]
mod tests {
    type Target = (&'static str, fn(&[u8]));

    const TARGETS: [Target; 4] = [
        ("request", super::request),
        ("response", super::response),
        ("framing", super::framing),
        ("path", super::path),
    ];

    #[test]
    fn seeds_and_past_findings_pass() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds");
        for (name, check) in TARGETS {
            let mut count = 0;
            for entry in std::fs::read_dir(root.join(name)).unwrap() {
                let path = entry.unwrap().path();
                eprintln!("{}", path.display());
                check(&std::fs::read(path).unwrap());
                count += 1;
            }
            assert!(count > 0, "no seeds for {name}");
        }
    }

    /// A short run without a fuzzer: seeds with a few random changes.
    #[test]
    fn changed_seeds_pass() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds");
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut random = |below: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % below as u64).unwrap()
        };
        const BYTES: &[u8] = b"\r\n\r\n :;,%/.0159afx\t\0\x7f\xff";
        for (name, check) in TARGETS {
            for entry in std::fs::read_dir(root.join(name)).unwrap() {
                let seed = std::fs::read(entry.unwrap().path()).unwrap();
                for _ in 0..2000 {
                    let mut input = seed.clone();
                    for _ in 0..=random(3) {
                        let at = random(input.len().max(1)).min(input.len());
                        match random(3) {
                            0 => input.insert(at, BYTES[random(BYTES.len())]),
                            1 if at < input.len() => drop(input.remove(at)),
                            _ if at < input.len() => input[at] = BYTES[random(BYTES.len())],
                            _ => {}
                        }
                    }
                    check(&input);
                }
            }
        }
    }
}
