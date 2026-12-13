//! Artists' photos: an album's MusicBrainz artist, their Wikidata item, and
//! its image on Wikimedia Commons (no key needed anywhere). The photo goes
//! into each of the artist's tracks as `block:artist`, stored once.

use libvork::{AttrValue, RecordView, TxStep};
use serde_json::Value;

/// MusicBrainz's "Various Artists": no one's photo.
pub const VARIOUS: &str = "89ad4ac3-39f7-470e-963a-56509c546377";
/// How long before an artist without a photo is looked up again.
pub const AGAIN_MS: i64 = 30 * 86_400_000;

/// Where photos come from.
pub trait Photos {
    /// A release's (first credited) artist; None for Various Artists.
    fn release_artist(&self, release: &str) -> Result<Option<String>, String>;
    /// An artist's photo; None when they have none.
    fn photo(&self, artist: &str) -> Result<Option<Vec<u8>>, String>;
}

/// The first credited artist in a MusicBrainz release.
pub fn parse_release_artist(json: &str) -> Option<String> {
    let v: Value = serde_json::from_str(json).ok()?;
    let id = v.get("artist-credit")?.get(0)?.get("artist")?.get("id")?.as_str()?;
    (id != VARIOUS).then(|| id.to_string())
}

/// The Wikidata item a MusicBrainz artist links to (`Q…`).
pub fn parse_wikidata(json: &str) -> Option<String> {
    let v: Value = serde_json::from_str(json).ok()?;
    v.get("relations")?.as_array()?.iter().find_map(|rel| {
        let url = rel.get("url")?.get("resource")?.as_str()?;
        let q = url.strip_prefix("https://www.wikidata.org/wiki/")?;
        (rel.get("type").and_then(Value::as_str) == Some("wikidata") && q.starts_with('Q')).then(|| q.to_string())
    })
}

/// The Commons file name of a Wikidata item's image (P18).
pub fn parse_image(json: &str, item: &str) -> Option<String> {
    let v: Value = serde_json::from_str(json).ok()?;
    let claim = v.get("entities")?.get(item)?.get("claims")?.get("P18")?.get(0)?;
    claim.get("mainsnak")?.get("datavalue")?.get("value")?.as_str().map(String::from)
}

/// A Commons file, scaled to `width`.
pub fn commons_url(file: &str, width: u32) -> String {
    format!("https://commons.wikimedia.org/wiki/Special:FilePath/{}?width={width}", crate::catalogue::encode(&file.replace(' ', "_")))
}

/// The release a record was matched to, when its artist is still to look up:
/// matched to MusicBrainz, not a person's (they lock `media.*`), and not looked
/// at in the last [`AGAIN_MS`].
pub fn release_to_look_up(r: &RecordView, now: i64) -> Option<String> {
    let attr = |k: &str| r.attrs.iter().find(|(x, _)| x == k).map(|(_, v)| v);
    if matches!(attr("media.by"), Some(AttrValue::Str(b)) if b == "person") {
        return None;
    }
    if let Some(AttrValue::Int(at)) = attr("media.artist.checked") {
        if now - at < AGAIN_MS {
            return None;
        }
    }
    match attr("media.source") {
        Some(AttrValue::Str(src)) => src.strip_prefix("musicbrainz:release/").map(String::from),
        _ => None,
    }
}

/// The writes for an artist's tracks: who they are, when looked at, and
/// their photo when there is one.
pub fn photo_steps(records: &[&RecordView], artist: Option<&str>, photo: Option<&str>, now: i64) -> Vec<TxStep> {
    records
        .iter()
        .map(|r| {
            let mut attrs = vec![("media.artist.checked".to_string(), AttrValue::Int(now))];
            if let Some(a) = artist {
                attrs.push(("media.artist".into(), AttrValue::Str(format!("musicbrainz:artist/{a}"))));
            }
            let blocks = photo.map(|p| {
                let (caps, set) = crate::write::with_block(r, "block:artist", p);
                attrs.extend(set);
                caps
            });
            TxStep::Set { id: r.id.clone(), attrs, unset: vec![], data: None, blocks }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(id: &str, attrs: &[(&str, AttrValue)], blocks: &[&str]) -> RecordView {
        RecordView { id: id.into(), attrs: attrs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(), blocks: blocks.iter().map(|b| b.to_string()).collect() }
    }
    fn s(v: &str) -> AttrValue {
        AttrValue::Str(v.into())
    }
    fn set(step: &TxStep, key: &str) -> Option<AttrValue> {
        match step {
            TxStep::Set { attrs, .. } => attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()),
            _ => None,
        }
    }

    #[test]
    fn a_releases_first_credited_artist() {
        let j = r#"{"artist-credit":[{"name":"Asia","artist":{"id":"6ec0a0a1-6d4b-4bcf-b4fa-2f0d6a2a1b33","name":"Asia"}},{"name":"x","artist":{"id":"other"}}]}"#;
        assert_eq!(parse_release_artist(j).as_deref(), Some("6ec0a0a1-6d4b-4bcf-b4fa-2f0d6a2a1b33"));
        let various = format!(r#"{{"artist-credit":[{{"artist":{{"id":"{VARIOUS}"}}}}]}}"#);
        assert_eq!(parse_release_artist(&various), None);
        assert_eq!(parse_release_artist("{}"), None);
    }

    #[test]
    fn an_artists_wikidata_item() {
        let j = r#"{"relations":[{"type":"official homepage","url":{"resource":"https://asia.example"}},{"type":"wikidata","url":{"resource":"https://www.wikidata.org/wiki/Q300393"}}]}"#;
        assert_eq!(parse_wikidata(j).as_deref(), Some("Q300393"));
        assert_eq!(parse_wikidata(r#"{"relations":[]}"#), None);
    }

    #[test]
    fn an_items_image() {
        let j = r#"{"entities":{"Q300393":{"claims":{"P18":[{"mainsnak":{"datavalue":{"value":"Asia 2008 band.jpg"}}}]}}}}"#;
        assert_eq!(parse_image(j, "Q300393").as_deref(), Some("Asia 2008 band.jpg"));
        assert_eq!(parse_image(r#"{"entities":{"Q1":{"claims":{}}}}"#, "Q1"), None);
    }

    #[test]
    fn a_commons_url() {
        assert_eq!(commons_url("Asia 2008 band.jpg", 600), "https://commons.wikimedia.org/wiki/Special:FilePath/Asia_2008_band.jpg?width=600");
        assert_eq!(commons_url("Björk & co.jpg", 600), "https://commons.wikimedia.org/wiki/Special:FilePath/Bj%C3%B6rk_%26_co.jpg?width=600");
    }

    #[test]
    fn which_records_are_looked_up() {
        let now = 100 * 86_400_000;
        let mb = s("musicbrainz:release/r1");
        assert_eq!(release_to_look_up(&rec("a", &[("media.source", mb.clone())], &["c"]), now).as_deref(), Some("r1"));
        assert_eq!(release_to_look_up(&rec("b", &[("media.source", mb.clone()), ("media.by", s("person"))], &["c"]), now), None, "a person's");
        assert_eq!(release_to_look_up(&rec("c", &[("media.source", mb.clone()), ("media.artist.checked", AttrValue::Int(now - 86_400_000))], &["c"]), now), None, "lately");
        assert!(release_to_look_up(&rec("d", &[("media.source", mb), ("media.artist.checked", AttrValue::Int(now - AGAIN_MS - 1))], &["c"]), now).is_some());
        assert_eq!(release_to_look_up(&rec("e", &[("media.source", s("tmdb:movie/1"))], &["c"]), now), None);
    }

    #[test]
    fn the_photo_is_a_block_after_the_content_and_the_cover() {
        let r = rec("a", &[("media.source", s("musicbrainz:release/r1")), ("block:cover", AttrValue::Int(1))], &["content", "cover"]);
        let steps = photo_steps(&[&r], Some("art1"), Some("photo"), 5);
        match &steps[0] {
            TxStep::Set { id, blocks, .. } => {
                assert_eq!(id, "a");
                assert_eq!(blocks.as_deref(), Some(&["content".to_string(), "cover".to_string(), "photo".to_string()][..]));
            }
            _ => panic!(),
        }
        assert_eq!(set(&steps[0], "block:artist"), Some(AttrValue::Int(2)));
        assert_eq!(set(&steps[0], "block:cover"), Some(AttrValue::Int(1)));
        assert_eq!(set(&steps[0], "media.artist"), Some(s("musicbrainz:artist/art1")));
        assert_eq!(set(&steps[0], "media.artist.checked"), Some(AttrValue::Int(5)));
    }

    #[test]
    fn without_a_photo_only_the_look_is_written() {
        let r = rec("a", &[], &["content"]);
        let steps = photo_steps(&[&r], None, None, 5);
        match &steps[0] {
            TxStep::Set { blocks, .. } => assert!(blocks.is_none()),
            _ => panic!(),
        }
        assert_eq!(set(&steps[0], "media.artist"), None);
        assert_eq!(set(&steps[0], "media.artist.checked"), Some(AttrValue::Int(5)));
    }
}
