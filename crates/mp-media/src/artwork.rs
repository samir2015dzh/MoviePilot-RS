//! 刮削图片的候选筛选：在同一来源已有的图片里按分辨率、有无文字优先（官方 v3.4.2 的 `app/domain/artwork.py`）。

use serde_json::Value;

use crate::text::{Record, py_str, py_strip};

/// 普通背景图优先的分辨率。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackdropSize {
    /// 至少 1920×1080、不到 4K
    FullHd,
    /// 至少 3840×2160
    Uhd,
}

/// 电影与整剧的海报、普通背景图优先选什么样的；缺省时都按来源自己的规则选。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CandidateFilter {
    /// 海报优先像素最多的
    pub largest_poster: bool,
    /// 背景图优先的分辨率
    pub backdrop: Option<BackdropSize>,
    /// 背景图优先没有文字的
    pub textless_backdrop: bool,
}

impl CandidateFilter {
    /// 是否什么都没有指定。
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// 符合偏好的候选；为空表示沿用来源的默认结果。`kind` 为 `poster` 或 `backdrop`，其他类型不筛选。
    #[must_use]
    pub fn pick<'a>(&self, kind: &str, images: &[&'a Record]) -> Vec<&'a Record> {
        let area = |image: &Record| {
            let (width, height) = dimensions(image);
            width * height
        };
        match kind {
            "poster" if self.largest_poster => {
                let largest = images.iter().map(|image| area(image)).max().unwrap_or(0);
                let found = images.iter().copied();
                found
                    .filter(|image| largest > 0 && area(image) == largest)
                    .collect()
            }
            "backdrop" => {
                let sized: Vec<&Record> = images
                    .iter()
                    .copied()
                    .filter(|image| {
                        let (width, height) = dimensions(image);
                        let uhd = width >= 3840 && height >= 2160;
                        match self.backdrop {
                            Some(BackdropSize::Uhd) => uhd,
                            Some(BackdropSize::FullHd) => width >= 1920 && height >= 1080 && !uhd,
                            None => false,
                        }
                    })
                    .collect();
                if !self.textless_backdrop {
                    return sized;
                }
                let pool = if sized.is_empty() { images } else { &sized };
                let textless: Vec<&Record> = pool
                    .iter()
                    .copied()
                    .filter(|image| is_textless(image))
                    .collect();
                if textless.is_empty() { sized } else { textless }
            }
            _ => Vec::new(),
        }
    }
}

/// 宽高像素数，任一项无效时都为 0。
fn dimensions(image: &Record) -> (u64, u64) {
    let side = |name: &str| {
        let value = image.get(name)?;
        py_strip(&py_str(value))
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
    };
    side("width").zip(side("height")).unwrap_or_default()
}

/// 来源明确标成没有语言的才算无文字；没有语言字段表示不知道。
fn is_textless(image: &Record) -> bool {
    let Some(language) = image.get("iso_639_1").or_else(|| image.get("lang")) else {
        return false;
    };
    language == &Value::Null
        || matches!(
            py_strip(&py_str(language)).to_lowercase().as_str(),
            "" | "00" | "null" | "zxx"
        )
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{BackdropSize, CandidateFilter};
    use crate::text::Record;

    fn picked(filter: CandidateFilter, kind: &str, images: &Value) -> Vec<u64> {
        let images: Vec<&Record> = images
            .as_array()
            .unwrap()
            .iter()
            .map(|image| image.as_object().unwrap())
            .collect();
        let found = filter.pick(kind, &images);
        found.iter().map(|i| i["id"].as_u64().unwrap()).collect()
    }

    #[test]
    fn posters_prefer_the_most_pixels() {
        let images = json!([
            {"id": 1, "width": 1000, "height": 1500},
            {"id": 2, "width": "2000", "height": "3000"},
            {"id": 3, "width": 2000, "height": 3000},
            {"id": 4, "width": 9000},
        ]);
        let filter = CandidateFilter {
            largest_poster: true,
            ..CandidateFilter::default()
        };
        assert_eq!(picked(filter, "poster", &images), [2, 3]);
        assert!(picked(filter, "logo", &images).is_empty());
        assert!(picked(CandidateFilter::default(), "poster", &images).is_empty());
        assert!(picked(filter, "poster", &json!([{"id": 1}])).is_empty());
    }

    #[test]
    fn backdrops_prefer_size_then_textless() {
        let images = json!([
            {"id": 1, "width": 3840, "height": 2160, "iso_639_1": "en"},
            {"id": 2, "width": 3840, "height": 2160, "iso_639_1": null},
            {"id": 3, "width": 1920, "height": 1080, "lang": "zh"},
            {"id": 4, "width": 1280, "height": 720, "lang": "00"},
            {"id": 5, "width": 1280, "height": 720},
        ]);
        let filter = |backdrop, textless_backdrop| CandidateFilter {
            backdrop,
            textless_backdrop,
            ..CandidateFilter::default()
        };
        let uhd = Some(BackdropSize::Uhd);
        assert_eq!(picked(filter(uhd, false), "backdrop", &images), [1, 2]);
        assert_eq!(picked(filter(uhd, true), "backdrop", &images), [2]);
        // 1080p 里没有无文字的，仍用 1080p。
        let full_hd = Some(BackdropSize::FullHd);
        assert_eq!(picked(filter(full_hd, true), "backdrop", &images), [3]);
        assert_eq!(picked(filter(None, true), "backdrop", &images), [2, 4]);
    }
}
