use anyhow::{Result, bail, ensure};
#[derive(Default)]
pub struct ParameterSets {
    sets: [Option<Vec<u8>>; 3],
    length_size: Option<usize>,
}
pub struct AccessUnit {
    pub parameters: Option<Vec<u8>>,
    pub frame: Vec<u8>,
    pub keyframe: bool,
}
fn starts(data: &[u8]) -> Vec<(usize, usize)> {
    let mut out = vec![];
    let mut i = 0;
    while i + 3 <= data.len() {
        let len = if data[i..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if data[i..].starts_with(&[0, 0, 1]) {
            3
        } else {
            i += 1;
            continue;
        };
        out.push((i, len));
        i += len;
    }
    out
}
fn length_prefixed(data: &[u8], size: usize) -> Option<Vec<&[u8]>> {
    let mut nals = vec![];
    let mut rest = data;
    while !rest.is_empty() {
        let prefix = rest.get(..size)?;
        let len = prefix.iter().fold(0usize, |n, b| (n << 8) | *b as usize);
        rest = &rest[size..];
        let nal = rest.get(..len)?;
        if !valid_header(nal) {
            return None;
        }
        nals.push(nal);
        rest = &rest[len..];
    }
    (!nals.is_empty()).then_some(nals)
}
fn valid_header(nal: &[u8]) -> bool {
    nal.len() >= 2 && nal[0] & 0x81 == 0 && nal[1] & 0xf8 == 0 && nal[1] & 7 != 0
}
fn split(data: &[u8], length_size: Option<usize>) -> Result<Vec<&[u8]>> {
    ensure!(!data.is_empty(), "empty HEVC sample");
    // Test complete length-prefixed framing first: a length or NAL may contain 00 00 01.
    // Only hvcC may declare 1-/3-byte lengths; probing them corrupts raw NALs.
    for size in length_size.into_iter().chain([4, 2]) {
        if let Some(nals) = length_prefixed(data, size) {
            return Ok(nals);
        }
    }
    // Some MFTs expose HEVCDecoderConfigurationRecord (hvcC) as their sequence header.
    if data.len() >= 23 && data[0] == 1 {
        let mut rest = &data[23..];
        let mut nals = vec![];
        for _ in 0..data[22] {
            ensure!(rest.len() >= 3, "truncated hvcC array");
            let count = u16::from_be_bytes([rest[1], rest[2]]);
            rest = &rest[3..];
            for _ in 0..count {
                ensure!(rest.len() >= 2, "truncated hvcC length");
                let n = u16::from_be_bytes([rest[0], rest[1]]) as usize;
                rest = &rest[2..];
                ensure!(
                    rest.len() >= n && valid_header(&rest[..n]),
                    "invalid hvcC NAL"
                );
                nals.push(&rest[..n]);
                rest = &rest[n..];
            }
        }
        ensure!(rest.is_empty() && !nals.is_empty(), "invalid hvcC arrays");
        return Ok(nals);
    }
    let markers = starts(data);
    if !markers.is_empty() {
        ensure!(
            data[..markers[0].0].iter().all(|b| *b == 0),
            "garbage before Annex B"
        );
        let mut nals = vec![];
        for (i, (offset, len)) in markers.iter().enumerate() {
            let end = markers.get(i + 1).map_or(data.len(), |s| s.0);
            let mut nal = &data[offset + len..end];
            // Annex B trailing_zero_8bits are outside the NAL (PROTOCOL.md 5.2).
            while nal.last() == Some(&0) {
                nal = &nal[..nal.len() - 1];
            }
            ensure!(valid_header(nal), "invalid Annex B NAL header");
            nals.push(nal);
        }
        return Ok(nals);
    }
    // Single raw NAL samples are also unambiguous when no framing was found.
    ensure!(
        valid_header(data) && (data[0] >> 1) & 63 <= 40,
        "unrecognized HEVC sample framing"
    );
    Ok(vec![data])
}
impl ParameterSets {
    pub fn convert(&mut self, data: &[u8]) -> Result<AccessUnit> {
        let nals = split(data, self.length_size)?;
        if data.len() >= 23 && data[0] == 1 {
            self.length_size = Some((data[21] & 3) as usize + 1);
        }
        let mut frame = vec![];
        let mut keyframe = false;
        for nal in nals {
            let ty = (nal[0] >> 1) & 63;
            if (32..=34).contains(&ty) {
                ensure!(nal.len() <= u16::MAX as usize, "oversized parameter set");
                self.sets[(ty - 32) as usize] = Some(nal.to_vec());
            } else {
                keyframe |= (16..=23).contains(&ty);
                frame.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                frame.extend_from_slice(nal);
            }
        }
        let parameters = if keyframe {
            Some(self.payload()?)
        } else {
            None
        };
        if keyframe {
            ensure!(
                frame.len() < 2 << 20,
                "HEVC keyframe exceeds Android 2 MiB budget"
            );
        }
        Ok(AccessUnit {
            parameters,
            frame,
            keyframe,
        })
    }
    pub fn payload(&self) -> Result<Vec<u8>> {
        let mut result = vec![4, 3];
        for set in &self.sets {
            let Some(set) = set else {
                bail!("keyframe without VPS/SPS/PPS")
            };
            result.extend_from_slice(&(set.len() as u16).to_be_bytes());
            result.extend_from_slice(set);
        }
        Ok(result)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }
    #[test]
    fn kotlin_parameter_vector_and_frame() {
        let sets = [
            hex("40010c01ffff216000000300b0000003000003007b3c09"),
            hex("420101216000000300b0000003000003007ba002f4803b9f79cf924489bf97136008"),
            hex("4401c0252f053240"),
        ];
        let mut data = vec![];
        let mut expected = vec![4, 3];
        for set in &sets {
            data.extend_from_slice(&[0, 0, 0, 1]);
            data.extend(set);
            expected.extend_from_slice(&(set.len() as u16).to_be_bytes());
            expected.extend(set);
        }
        data.extend_from_slice(&[0, 0, 1, 0x26, 1, 0, 0, 0, 1, 0x7e, 1]);
        let mut p = ParameterSets::default();
        let au = p.convert(&data).unwrap();
        assert_eq!(au.parameters, Some(expected.clone()));
        assert!(au.keyframe);
        assert_eq!(au.frame, hex("000000022601000000027e01"));
        assert_eq!(
            p.convert(&hex("0000012601")).unwrap().parameters,
            Some(expected)
        );
        assert!(!p.convert(&hex("0000010201")).unwrap().keyframe);
    }
    #[test]
    fn accepts_length_prefixes_without_stripping_nal_bytes() {
        for size in [2, 4] {
            let nal = [2, 1, 0, 0];
            let mut bytes = (nal.len() as u32).to_be_bytes()[4 - size..].to_vec();
            bytes.extend(nal);
            assert_eq!(
                ParameterSets::default().convert(&bytes).unwrap().frame,
                [0, 0, 0, 4, 2, 1, 0, 0]
            );
        }
        // Embedded start-code-like data must not be mistaken for Annex B.
        let bytes = [0, 0, 0, 8, 2, 1, 0, 0, 1, 2, 3, 4];
        assert_eq!(
            ParameterSets::default().convert(&bytes).unwrap().frame,
            bytes
        );
    }
    #[test]
    fn accepts_leading_and_trailing_annex_zeros_and_raw_nal() {
        let expected = vec![0, 0, 0, 2, 2, 1];
        for bytes in [vec![0, 0, 0, 0, 1, 2, 1, 0, 0], vec![2, 1]] {
            assert_eq!(
                ParameterSets::default().convert(&bytes).unwrap().frame,
                expected
            );
        }
    }
    #[test]
    fn three_byte_annex_b_is_not_a_four_byte_length() {
        for b0 in [0x02, 0x26, 0x40, 0x42, 0x44] {
            let mut bytes = vec![0x55; 4 + 256 + b0 as usize];
            bytes[..5].copy_from_slice(&[0, 0, 1, b0, 1]);
            // Includes the review's 262-byte P-frame and 298-byte IDR.
            assert_eq!(split(&bytes, None).unwrap(), vec![&bytes[3..]]);
            assert_eq!(split(&bytes, None).unwrap()[0][0], b0);
        }
    }
    #[test]
    fn raw_nal_is_not_a_one_byte_length() {
        for b0 in [0x02, 0x40, 0x42, 0x44] {
            let mut bytes = vec![0x55; 1 + b0 as usize];
            bytes[..2].copy_from_slice(&[b0, 1]);
            // Includes the review's 65-byte VPS.
            assert_eq!(split(&bytes, None).unwrap(), vec![bytes.as_slice()]);
        }
    }
    #[test]
    fn rejects_nonzero_layer_ids_in_every_framing() {
        for nal in [[3, 1], [2, 9]] {
            assert!(!valid_header(&nal));
            assert!(split(&nal, None).is_err());
            assert!(split(&[0, 0, 1, nal[0], nal[1]], None).is_err());
            // A two-byte length can also be a valid raw type-0 NAL header. Check
            // the length parser directly rather than forbidding that raw fallback.
            assert!(length_prefixed(&[0, 2, nal[0], nal[1]], 2).is_none());
            assert!(split(&[0, 0, 0, 2, nal[0], nal[1]], None).is_err());
        }
    }
    #[test]
    fn hvcc_declares_short_and_three_byte_lengths() {
        for size in [1, 3] {
            let mut config = vec![0; 23];
            config[0] = 1;
            config[21] = (size - 1) as u8;
            config[22] = 3;
            for ty in [32u8, 33, 34] {
                config.extend([ty, 0, 1, 0, 2, ty << 1, 1]);
            }
            let mut sets = ParameterSets::default();
            sets.convert(&config).unwrap();
            let mut sample = 4u32.to_be_bytes()[4 - size..].to_vec();
            sample.extend([0x26, 1, 0, 0]);
            let au = sets.convert(&sample).unwrap();
            assert!(au.keyframe && au.parameters.is_some());
            assert_eq!(au.frame, [0, 0, 0, 4, 0x26, 1, 0, 0]);
        }
    }
    #[test]
    fn hvcc_sequence_header_then_keyframe() {
        let mut config = vec![0; 23];
        config[0] = 1;
        config[2..5].copy_from_slice(&[0, 0, 1]); // An hvcC profile field can resemble a start code.
        config[21] = 3;
        config[22] = 3;
        for ty in [32u8, 33, 34] {
            config.extend([ty, 0, 1, 0, 2, ty << 1, 1]);
        }
        let mut sets = ParameterSets::default();
        assert!(sets.convert(&config).unwrap().frame.is_empty());
        assert!(
            sets.convert(&[0, 0, 0, 2, 0x26, 1])
                .unwrap()
                .parameters
                .is_some()
        );
        for len in 0..config.len() {
            assert!(ParameterSets::default().convert(&config[..len]).is_err());
        }
    }
    #[test]
    fn rejects_garbage_truncation_and_recovers_on_next_sample() {
        let mut sets = ParameterSets::default();
        for bad in [
            vec![0xff, 0, 0, 1, 2, 1],
            vec![0, 0, 0, 20, 2, 1],
            vec![0, 0, 1, 0x80, 1],
            vec![0, 0, 1, 2, 0],
        ] {
            assert!(sets.convert(&bad).is_err());
            assert!(sets.convert(&[0, 0, 1, 2, 1]).is_ok());
        }
    }
    #[test]
    fn rejects_bad_stream_and_missing_sets() {
        for data in [&[][..], &[1, 2, 3], &[0, 0, 1], &[0, 0, 1, 0x26, 1]] {
            assert!(ParameterSets::default().convert(data).is_err());
        }
    }
}
