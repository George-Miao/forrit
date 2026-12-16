use bt_bencode::{Deserializer, Value, value::Number};
use ractor::ActorProcessingErr;
use serde::{Deserialize, de::IgnoredAny};
use sha1::{Digest, Sha1};
use sha2::Sha256;

use crate::REQ;

#[derive(Deserialize)]
struct Info {
    #[serde(rename = "meta version")]
    version: Option<u64>,
    name: String,
    #[serde(rename = "piece length")]
    _piece_length: u32,
    length: Option<u64>,
    files: Option<Vec<Value>>,
    #[serde(rename = "file tree")]
    file_tree: Option<Value>,
}

pub struct TorrentInfo {
    pub name: String,
    pub info_hash: String,
    pub size: u64,
}

pub fn number_to_u64(n: &Number) -> u64 {
    match n {
        Number::Signed(x) => *x as _,
        Number::Unsigned(x) => *x as _,
    }
}

fn length(file: &Value) -> Option<u64> {
    let Value::Dict(fields) = file else { return None };
    let Value::Int(len) = fields.get(b"length".as_slice())? else {
        return None;
    };
    Some(number_to_u64(len))
}

fn tree_size(tree: &Value) -> Option<u64> {
    let Value::Dict(children) = tree else { return None };
    if let Some(file) = children.get(b"".as_slice()) {
        return length(file);
    }
    children
        .values()
        .try_fold(0u64, |size, child| size.checked_add(tree_size(child)?))
}

fn parse_torrent(bytes: &[u8]) -> Result<TorrentInfo, ActorProcessingErr> {
    let [b'd', fields @ .., b'e'] = bytes else {
        return Err("expected a torrent dictionary".into());
    };
    // BEP 3 and BEP 52 hash the original info dictionary. Re-encoding the
    // fields can reorder keys, and copying the piece hashes isn't necessary.
    let mut de = Deserializer::from_slice(fields);
    let mut result = None;
    while de.byte_offset() < fields.len() {
        if <&[u8]>::deserialize(&mut de)? != b"info" {
            IgnoredAny::deserialize(&mut de)?;
            continue;
        }
        if result.is_some() {
            return Err("duplicate torrent info dictionary".into());
        }
        let start = de.byte_offset();
        let info = Info::deserialize(&mut de)?;
        let raw = &fields[start..de.byte_offset()];
        // qBittorrent identifies a hybrid torrent by its v1 hash.
        let info_hash = if info.version == Some(2) && info.length.is_none() && info.files.is_none() {
            hex::encode(Sha256::digest(raw))
        } else {
            hex::encode(Sha1::digest(raw))
        };
        let size = if let Some(length) = info.length {
            Some(length)
        } else if let Some(files) = info.files {
            files
                .iter()
                .try_fold(0u64, |size, file| size.checked_add(length(file)?))
        } else {
            info.file_tree.as_ref().and_then(tree_size)
        };
        result = Some(TorrentInfo {
            name: info.name,
            info_hash,
            size: size.unwrap_or_default(),
        });
    }
    result.ok_or_else(|| "missing torrent info dictionary".into())
}

pub async fn get_torrent_info(url: &str) -> Result<TorrentInfo, ActorProcessingErr> {
    let bytes = REQ.get(url).send().await?.bytes().await?;
    parse_torrent(&bytes)
}

#[cfg(test)]
mod tests {
    use super::parse_torrent;

    #[test]
    fn hashes_the_original_dictionary_not_an_embedded_key_or_a_sorted_copy() {
        let info = parse_torrent(
            b"d7:comment6:4:info4:infod4:name1:x6:lengthi1e12:piece lengthi16384e6:pieces20:01234567890123456789e6:source1:se",
        )
        .unwrap();
        assert_eq!(info.info_hash, "f2d7abb716afd17b038731e0f57aee568f7ecf30");
        assert_eq!(info.size, 1);
    }

    #[test]
    fn uses_the_full_v2_hash_but_preserves_v1_identity_for_hybrids() {
        let v2 = parse_torrent(
            b"d4:infod9:file treed1:xd0:d6:lengthi1e11:pieces root32:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaeee\
              12:meta versioni2e4:name1:x12:piece lengthi16384ee12:piece layersdee",
        )
        .unwrap();
        assert_eq!(
            v2.info_hash,
            "a57eb9c2ed044b3e4f699b06241aec9813f4e99605c6253037308c3776b9a67f"
        );
        assert_eq!(v2.size, 1);

        let hybrid = parse_torrent(
            b"d4:infod9:file treed1:xd0:d6:lengthi1e11:pieces root32:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaeee\
              6:lengthi1e12:meta versioni2e4:name1:x12:piece lengthi16384e6:pieces20:01234567890123456789e12:piece layersdee",
        )
        .unwrap();
        assert_eq!(hybrid.info_hash, "d279dcb0720b0774f6a64e06a4c5f441ef7807a3");
    }

    #[test]
    fn rejects_missing_duplicate_and_incomplete_info() {
        let info = "4:infod4:name1:x12:piece lengthi16384ee";
        for input in [
            "de".to_owned(),
            format!("d{info}{info}e"),
            format!("d{info}"),
            format!("d{info}1:xe"),
        ] {
            assert!(parse_torrent(input.as_bytes()).is_err());
        }
    }
}
