//! 候选列表的展示内容：`mp-notify` 需要的媒体与资源卡片。

use mp_download::submission::DownloadContext;
use mp_download::submission::context::{media_title_year, message_image, poster_image};
use mp_meta::{ParseOptions, parse_metainfo};
use mp_notify::cards::{MediaCard, TorrentCard};
use mp_recognize::MediaInfo;
use serde_json::Value;

/// 媒体卡片。
#[must_use]
pub fn media_card(media: &MediaInfo) -> MediaCard {
    let filled = |text: String| Some(text).filter(|text| !text.is_empty());
    MediaCard {
        title_year: media_title_year(media),
        media_type: media.media_type().map(|kind| kind.as_str().to_owned()),
        vote_average: media.get("vote_average").cloned().unwrap_or(Value::Null),
        detail_link: filled(media.detail_link()),
        message_image: filled(message_image(media)),
        poster_image: filled(poster_image(media)),
    }
}

/// 资源卡片；只取展示用的字段，不带下载地址与站点凭据。没有种子信息时为 `None`。
#[must_use]
pub fn torrent_card(context: &DownloadContext, options: &ParseOptions) -> Option<TorrentCard> {
    let torrent = context.torrent.as_ref()?;
    let field = |name: &str| torrent.get(name).cloned().unwrap_or(Value::Null);
    let title = torrent.title();
    let description = torrent.description();
    let meta = parse_metainfo(
        title.as_deref().unwrap_or_default(),
        description.as_deref(),
        None,
        options,
    );
    Some(TorrentCard {
        site_name: torrent.site_name(),
        size: field("size"),
        seeders: field("seeders"),
        page_url: torrent.str_field("page_url"),
        uploadvolumefactor: field("uploadvolumefactor"),
        downloadvolumefactor: field("downloadvolumefactor"),
        media: context.media.as_ref().map(media_card),
        season_episode: meta.season_episode(),
        resource_term: meta.resource_term(),
        video_term: meta.video_term(),
        release_group: meta.release_group(),
        volume_factor: torrent.volume_factor().to_owned(),
        title,
        description,
    })
}
