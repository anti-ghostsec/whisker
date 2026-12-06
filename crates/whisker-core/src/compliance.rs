//! Checks that the messages Whisker sends are shown by other apps the way
//! they're meant to be: a picture as a picture, not as a file to download.
//! See docs/CLIENT_COMPAT.md for the rules and where they come from.

use serde_json::Value;

/// How Element Web shows a message (`content` of an `m.room.message`, or
/// of an `m.sticker` when `sticker`).
#[derive(Debug, PartialEq, Eq)]
pub enum Tile {
    Image,
    Video,
    Sticker,
    /// The generic "file" tile: a name, a size and a download button.
    File,
    Other,
}

fn major(mime: &str) -> &str {
    mime.split('/').next().unwrap_or("")
}

/// The type Element's `mime` package gives a file name, by its extension.
fn type_from_name(name: &str) -> Option<String> {
    let ext = std::path::Path::new(name).extension()?.to_str()?;
    mime_guess::from_ext(ext).first().map(|m| m.essence_str().to_owned())
}

/// Element Web's choice (apps/web/src/components/views/messages/MessageEvent.tsx,
/// `validateImageOrVideoMimetype` and `validateStickerMimetype`).
pub fn element_tile(content: &Value, sticker: bool) -> Tile {
    let thumb_ok = content["info"]["thumbnail_info"]["mimetype"].as_str().is_none_or(|m| major(m) == "image");
    let mimetype = content["info"]["mimetype"].as_str();
    if sticker {
        return if thumb_ok && mimetype.is_none_or(|m| major(m) == "image") { Tile::Sticker } else { Tile::File };
    }
    let wanted = match content["msgtype"].as_str() {
        Some("m.image") => Tile::Image,
        Some("m.video") => Tile::Video,
        Some("m.file") => return Tile::File,
        _ => return Tile::Other,
    };
    // The spec: without `filename`, the body is the file's name.
    let Some(name) = content["filename"].as_str().or(content["body"].as_str()).filter(|n| !n.is_empty()) else { return Tile::File };
    if !thumb_ok {
        return Tile::File;
    }
    let Some(from_name) = type_from_name(name) else { return Tile::File };
    if !matches!(major(&from_name), "image" | "video") {
        return Tile::File;
    }
    if let Some(m) = mimetype
        && (!matches!(major(m), "image" | "video") || major(m) != major(&from_name))
    {
        return Tile::File;
    }
    wanted
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::upload::{UploadOptions, prepare, upload, with_caption};
    use matrix_sdk::ruma::events::room::MediaSource;
    use matrix_sdk::ruma::events::room::message::MessageType;
    use serde_json::json;

    fn content(m: &MessageType) -> Value {
        serde_json::to_value(m).unwrap()
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let img = image::RgbaImage::from_fn(w, h, |x, y| image::Rgba([(x % 256) as u8, (y % 256) as u8, 128, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    /// The rules themselves, on the event from the report: a picture sent
    /// with only its sticker name was shown as a file.
    #[test]
    fn the_rules_match_element() {
        let reported = json!({ "body": "hee_hee", "msgtype": "m.image", "info": { "mimetype": "image/png", "w": 180, "h": 256, "size": 397643 }, "file": {} });
        assert_eq!(element_tile(&reported, false), Tile::File);
        let fixed = json!({ "body": "hee_hee.png", "msgtype": "m.image", "info": { "mimetype": "image/png" } });
        assert_eq!(element_tile(&fixed, false), Tile::Image);
        // A caption is the body; the name is in `filename`.
        let captioned = json!({ "body": "look at this", "filename": "cat.jpg", "msgtype": "m.image", "info": { "mimetype": "image/jpeg" } });
        assert_eq!(element_tile(&captioned, false), Tile::Image);
        // A name saying one kind and a type saying another.
        let mismatched = json!({ "body": "clip.mp4", "msgtype": "m.image", "info": { "mimetype": "image/png" } });
        assert_eq!(element_tile(&mismatched, false), Tile::File);
        let bad_thumb = json!({ "body": "a.png", "msgtype": "m.image", "info": { "mimetype": "image/png", "thumbnail_info": { "mimetype": "text/html" } } });
        assert_eq!(element_tile(&bad_thumb, false), Tile::File);
    }

    /// Stickers, saved from plain and from encrypted chats.
    #[test]
    fn stickers_show_as_pictures() {
        for (source, mime) in [
            (MediaSource::Plain("mxc://x.org/cat".into()), "image/png"),
            (MediaSource::Plain("mxc://x.org/cat".into()), "image/webp"),
            (MediaSource::Plain("mxc://x.org/cat".into()), "image/gif"),
            (MediaSource::Plain("mxc://x.org/cat".into()), "image/jpeg"),
        ] {
            let m = crate::timeline::Media {
                kind: crate::timeline::MediaKind::Image,
                source,
                thumbnail: None,
                name: "whatever".into(),
                mime: Some(mime.into()),
                size: Some(1000),
                width: Some(300),
                height: Some(200),
                linked: false,
                duration: None,
            };
            let s = crate::stickers::Sticker::from_media("hee_hee", &m).unwrap();
            assert_eq!(element_tile(&content(&s.message().unwrap()), false), Tile::Image, "{mime}");
        }
    }

    /// Pictures as Whisker uploads them, with and without a caption, named
    /// or not, with hashed names or the original ones.
    #[tokio::test]
    async fn uploaded_pictures_show_as_pictures() {
        use wiremock::matchers::{method, path_regex};
        let mock = matrix_sdk::test_utils::mocks::MatrixMockServer::new().await;
        let client = mock.client_builder().build().await;
        let room = mock.sync_joined_room(&client, matrix_sdk::ruma::room_id!("!r:localhost")).await;
        mock.mock_room_state_encryption().plain().mount().await;
        wiremock::Mock::given(path_regex("/media/config$"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({"m.upload.size": 50_000_000})))
            .mount(mock.server())
            .await;
        wiremock::Mock::given(method("POST"))
            .and(path_regex("/upload$"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({"content_uri": "mxc://localhost/x"})))
            .mount(mock.server())
            .await;
        for hash_names in [true, false] {
            for encrypt in [false, true] {
                for name in ["hee_hee", "photo.png", "Screenshot 2026-12-06", "weird.PNG"] {
                    let opts = UploadOptions { hash_names, ..Default::default() };
                    // Big enough to get a preview too.
                    let file = prepare(name, png(1600, 1200), &opts, None);
                    let m = upload(&room, file, encrypt, |_| ()).await.unwrap();
                    let what = format!("{name}, hashed names {hash_names}, encrypted {encrypt}");
                    assert_eq!(element_tile(&content(&m), false), Tile::Image, "{what}");
                    let captioned = with_caption(m, "a caption, with *Markdown*");
                    assert_eq!(element_tile(&content(&captioned), false), Tile::Image, "captioned: {what}");
                }
            }
        }
    }
}
