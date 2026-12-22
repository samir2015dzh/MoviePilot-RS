//! 按来源编号读取的媒体资料（工单 #89；Python `app/chain/tmdb.py`、`app/chain/douban.py` 的异步方法，以及 TMDB、
//! 豆瓣模块里对应的 `async_tmdb_*`、`async_douban_*`）。
//!
//! 每个方法对应一次模块调用：模块内出错交给 [`crate::RecognitionHooks::module_error`] 记录，结果视为没有。人物、
//! 单集返回来源的原始条目，由接口层按响应模型校验；Python 在模块内构造这些模型，校验失败同样只丢弃这次调用的结果，
//! 接口层用 [`RecognitionChain::invalid_result`] 记录。

use mp_media::Record;
use mp_media::text::truthy;
use mp_meta::MediaType;
use serde_json::Value;

use crate::chain::RecognitionChain;
use crate::error::ModuleError;
use crate::identity::TMDB;
use crate::media_info::MediaInfo;
use crate::projection::{ProjectionContext, ProjectionError};

/// TMDB 模块标识。
pub const TMDB_MODULE: &str = "TheMovieDbModule";
/// 豆瓣模块标识。
pub const DOUBAN_MODULE: &str = "DoubanModule";

/// 演员按电影还是电视剧查询时的模块方法名。
fn by_kind(kind: MediaType, movie: &'static str, tv: &'static str) -> &'static str {
    if kind == MediaType::Movie { movie } else { tv }
}

/// 来源条目不是对象（Python 对它调用 `.get` 时抛 `AttributeError`）。
fn not_an_object() -> ModuleError {
    ModuleError::new("AttributeError", "来源条目不是对象")
}

/// `MediaInfo(tmdb_info=item)`、`MediaInfo(douban_info=item)`：空值得到没有内容的媒体信息。
fn media<E: Into<ModuleError>>(
    item: &Value,
    project: impl Fn(&Record) -> Result<MediaInfo, E>,
) -> Result<MediaInfo, ModuleError> {
    match item {
        Value::Object(info) => project(info).map_err(Into::into),
        item if truthy(Some(item)) => Err(not_an_object()),
        _ => Ok(MediaInfo::new()),
    }
}

fn tmdb_medias(
    items: &[Value],
    projection: &ProjectionContext,
) -> Result<Vec<MediaInfo>, ModuleError> {
    let project = |info: &Record| Ok::<_, ModuleError>(MediaInfo::from_tmdb(info, projection));
    items.iter().map(|item| media(item, project)).collect()
}

fn douban_medias(
    items: &[Value],
    projection: &ProjectionContext,
) -> Result<Vec<MediaInfo>, ModuleError> {
    let project = |info: &Record| MediaInfo::from_douban(info, projection);
    items.iter().map(|item| media(item, project)).collect()
}

/// `MediaPerson(source="themoviedb", **person)`；条目自带 `source` 时 Python 报参数重复。
fn tmdb_person(person: Value) -> Result<Record, ModuleError> {
    let Value::Object(person) = person else {
        return Err(ModuleError::new("TypeError", "人物条目不是对象"));
    };
    if person.contains_key("source") {
        return Err(ModuleError::new("TypeError", "人物条目自带 source"));
    }
    let mut record = Record::new();
    record.insert("source".to_owned(), Value::from(TMDB));
    record.extend(person);
    Ok(record)
}

impl RecognitionChain {
    /// 模块返回的数据不符合响应模型：记录并由调用方视为没有结果（Python 在模块内抛 `ValidationError`）。
    pub fn invalid_result(&self, module: &'static str, method: &'static str, message: String) {
        self.module_failure(module, method, ModuleError::new("ValidationError", message));
    }

    /// TMDB 相似的电影或电视剧（`async_movie_similar`、`async_tv_similar`）。
    pub async fn tmdb_similar(&self, kind: MediaType, tmdb_id: i64) -> Vec<MediaInfo> {
        let Some(tmdb) = self.tmdb() else {
            return Vec::new();
        };
        let items = if kind == MediaType::Movie {
            tmdb.api().get_movie_similar(tmdb_id).await
        } else {
            tmdb.api().get_tv_similar(tmdb_id).await
        };
        self.isolated(
            TMDB_MODULE,
            by_kind(kind, "async_tmdb_movie_similar", "async_tmdb_tv_similar"),
            tmdb_medias(&items, tmdb.projection()),
        )
    }

    /// TMDB 推荐的电影或电视剧（`async_movie_recommend`、`async_tv_recommend`）。
    pub async fn tmdb_recommend(&self, kind: MediaType, tmdb_id: i64) -> Vec<MediaInfo> {
        let Some(tmdb) = self.tmdb() else {
            return Vec::new();
        };
        let items = if kind == MediaType::Movie {
            tmdb.api().get_movie_recommend(tmdb_id).await
        } else {
            tmdb.api().get_tv_recommend(tmdb_id).await
        };
        self.isolated(
            TMDB_MODULE,
            by_kind(
                kind,
                "async_tmdb_movie_recommend",
                "async_tmdb_tv_recommend",
            ),
            tmdb_medias(&items, tmdb.projection()),
        )
    }

    /// TMDB 合集里的电影（`async_tmdb_collection`）。
    pub async fn tmdb_collection(&self, collection_id: i64) -> Vec<MediaInfo> {
        let Some(tmdb) = self.tmdb() else {
            return Vec::new();
        };
        let items = tmdb.api().get_collection(collection_id).await;
        self.isolated(
            TMDB_MODULE,
            "async_tmdb_collection",
            tmdb_medias(&items.unwrap_or_default(), tmdb.projection()),
        )
    }

    /// TMDB 演员阵容的模块方法名。
    #[must_use]
    pub fn tmdb_credits_method(kind: MediaType) -> &'static str {
        by_kind(kind, "async_tmdb_movie_credits", "async_tmdb_tv_credits")
    }

    /// TMDB 演员阵容（`async_movie_credits`、`async_tv_credits`），每页 24 人，按 Python 切片语义分页。
    pub async fn tmdb_credits(&self, kind: MediaType, tmdb_id: i64, page: i64) -> Vec<Record> {
        let Some(tmdb) = self.tmdb() else {
            return Vec::new();
        };
        let items = if kind == MediaType::Movie {
            tmdb.api()
                .get_movie_credits(tmdb_id, Some(page), None)
                .await
        } else {
            tmdb.api().get_tv_credits(tmdb_id, Some(page), None).await
        };
        self.isolated(
            TMDB_MODULE,
            Self::tmdb_credits_method(kind),
            items.into_iter().map(tmdb_person).collect(),
        )
    }

    /// TMDB 人物详情（`async_person_detail`）：查不到时为空条目，出错时为 `None`。
    pub async fn tmdb_person(&self, person_id: i64) -> Option<Record> {
        let detail = self.tmdb()?.api().get_person_detail(person_id).await;
        let person = if detail.is_empty() {
            Ok(detail)
        } else {
            tmdb_person(Value::Object(detail))
        };
        self.isolated(TMDB_MODULE, "async_tmdb_person_detail", person.map(Some))
    }

    /// TMDB 人物参演作品（`async_person_credits`）：电影与电视剧合并后按日期倒序，每页 24 部。
    pub async fn tmdb_person_credits(&self, person_id: i64, page: i64) -> Vec<MediaInfo> {
        let Some(tmdb) = self.tmdb() else {
            return Vec::new();
        };
        let items = tmdb
            .api()
            .get_person_credits(person_id, Some(page), None)
            .await;
        self.isolated(
            TMDB_MODULE,
            "async_tmdb_person_credits",
            tmdb_medias(&items, tmdb.projection()),
        )
    }

    /// TMDB 某季（或剧集组某组）的全部集（`async_tmdb_episodes` 的原始数据）；剧集组为空串时视为没有指定。
    pub async fn tmdb_episodes(
        &self,
        tmdb_id: i64,
        season: i64,
        episode_group: Option<&str>,
    ) -> Vec<Value> {
        let Some(tmdb) = self.tmdb() else {
            return Vec::new();
        };
        let mut detail = match episode_group.filter(|group| !group.is_empty()) {
            Some(group) => tmdb.api().get_tv_group_detail(group, season).await,
            None => tmdb.api().get_tv_season_detail(tmdb_id, season).await,
        };
        match detail.remove("episodes") {
            Some(Value::Array(episodes)) => episodes,
            _ => Vec::new(),
        }
    }

    /// 豆瓣人物详情（`async_person_detail`）：查不到时只有 `source`，出错时为 `None`。
    pub async fn douban_person(&self, person_id: i64) -> Option<Record> {
        let module = self.douban()?.module();
        let person = module.person_detail(&person_id.to_string()).await;
        self.isolated(
            DOUBAN_MODULE,
            "async_douban_person_detail",
            person.map(Some),
        )
    }

    /// 豆瓣人物参演作品（`async_person_credits`），每页 20 部。
    pub async fn douban_person_credits(&self, person_id: i64, page: i64) -> Vec<MediaInfo> {
        let Some(douban) = self.douban() else {
            return Vec::new();
        };
        let works = douban
            .module()
            .person_credits(&person_id.to_string(), page)
            .await
            .map_err(ModuleError::from)
            .and_then(|works| douban_medias(&works, douban.projection()));
        self.isolated(DOUBAN_MODULE, "async_douban_person_credits", works)
    }

    /// 豆瓣演员阵容的模块方法名。
    #[must_use]
    pub fn douban_credits_method(kind: MediaType) -> &'static str {
        by_kind(
            kind,
            "async_douban_movie_credits",
            "async_douban_tv_credits",
        )
    }

    /// 豆瓣演员阵容（`async_movie_credits`、`async_tv_credits`）；出错时为 `None`。
    pub async fn douban_credits(&self, kind: MediaType, douban_id: &str) -> Option<Vec<Record>> {
        let module = self.douban()?.module();
        let persons = if kind == MediaType::Movie {
            module.movie_credits(douban_id).await
        } else {
            module.tv_credits(douban_id).await
        };
        self.isolated(
            DOUBAN_MODULE,
            Self::douban_credits_method(kind),
            persons.map(Some),
        )
    }

    /// 豆瓣推荐的电影或电视剧（`async_movie_recommend`、`async_tv_recommend`）。
    pub async fn douban_recommend(&self, kind: MediaType, douban_id: &str) -> Vec<MediaInfo> {
        let Some(douban) = self.douban() else {
            return Vec::new();
        };
        let items = if kind == MediaType::Movie {
            douban.module().movie_recommend(douban_id).await
        } else {
            douban.module().tv_recommend(douban_id).await
        };
        let medias = items.map_err(ModuleError::from).and_then(|items| {
            items
                .iter()
                .map(|info| Ok(MediaInfo::from_douban(info, douban.projection())?))
                .collect()
        });
        self.isolated(
            DOUBAN_MODULE,
            by_kind(
                kind,
                "async_douban_movie_recommend",
                "async_douban_tv_recommend",
            ),
            medias,
        )
    }

    /// 豆瓣详情（`async_douban_info`）：先按电影、再按电视剧查询；查不到、出错或被限流时为 `None`。
    ///
    /// # Errors
    ///
    /// 详情里的类型名无效。Python 在模块调用之外投影，这个错误不被隔离。
    pub async fn douban_info(&self, douban_id: &str) -> Result<Option<MediaInfo>, ProjectionError> {
        let Some(douban) = self.douban() else {
            return Ok(None);
        };
        let info = douban.module().douban_info(douban_id, None, false).await;
        self.isolated(DOUBAN_MODULE, "async_douban_info", info)
            .map(|info| MediaInfo::from_douban(&info, douban.projection()))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn items_follow_python_truthiness() {
        let project = |_: &Record| Ok::<_, ModuleError>(MediaInfo::new());
        for item in [
            json!(null),
            json!(0),
            json!(""),
            json!([]),
            json!({"id": 1}),
        ] {
            assert!(media(&item, project).is_ok(), "{item}");
        }
        for item in [json!(1), json!("x"), json!([1])] {
            let error = media(&item, project).unwrap_err();
            assert_eq!(error.class, "AttributeError", "{item}");
        }
    }

    #[test]
    fn person_source_is_fixed() {
        let person = tmdb_person(json!({"id": 1, "name": "n"})).unwrap();
        assert_eq!(person["source"], TMDB);
        for item in [json!({"id": 1, "source": "x"}), json!(null)] {
            assert_eq!(tmdb_person(item).unwrap_err().class, "TypeError");
        }
    }
}
