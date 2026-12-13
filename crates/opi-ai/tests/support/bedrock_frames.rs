//! Independent fixture encoder for Amazon EventStream string headers.

use serde_json::Value;

pub fn frame(body: &mut Vec<u8>, fields: &[(&str, &str)], payload: Value) {
    let headers: Vec<u8> = fields
        .iter()
        .flat_map(|(name, value)| {
            [name.len() as u8]
                .into_iter()
                .chain(name.bytes())
                .chain([7])
                .chain((value.len() as u16).to_be_bytes())
                .chain(value.bytes())
        })
        .collect();
    fn crc32(data: &[u8]) -> u32 {
        !data.iter().fold(u32::MAX, |acc, &byte| {
            (0..8).fold(acc ^ u32::from(byte), |crc, _| {
                (crc >> 1) ^ (0xedb88320 & 0_u32.wrapping_sub(crc & 1))
            })
        })
    }
    let payload = payload.to_string();
    let start = body.len();
    body.extend_from_slice(&((16 + headers.len() + payload.len()) as u32).to_be_bytes());
    body.extend_from_slice(&(headers.len() as u32).to_be_bytes());
    body.extend_from_slice(&crc32(&body[start..]).to_be_bytes());
    body.extend_from_slice(&headers);
    body.extend_from_slice(payload.as_bytes());
    body.extend_from_slice(&crc32(&body[start..]).to_be_bytes());
}
