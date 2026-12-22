//! 豆瓣资料接口（工单 #89；Python `app/api/endpoints/douban.py`），都要求登录令牌。
//!
//! | 路径（`{API_V1_STR}` 下） | 说明 |
//! |---|---|
//! | `GET /douban/person/{person_id}`、`/douban/person/credits/{person_id}` | 人物详情与参演作品，每页 20 部 |
//! | `GET /douban/credits/{doubanid}/{type_name}` | 演员阵容 |
//! | `GET /douban/recommend/{doubanid}/{type_name}` | 推荐 |
//! | `GET /douban/{doubanid}` | 详情：先按电影、再按电视剧查询 |
//!
//! 数据经识别链的豆瓣模块读取，与识别、搜索共用客户端、响应缓存与限流。豆瓣编号是任意文本，编码成一个路径段再请求
//! （见 `mp_media::text::path_segment`）；解码后含 `/` 的编号在 Python 里匹配不到路由，这里同样为 404。

use axum::extract::State;
use axum::http::Method;
use axum::response::Response;
use axum::routing::get;
use mp_recognize::RecognitionChain;
use mp_recognize::details::DOUBAN_MODULE;
use serde_json::Value;

use crate::AppState;
use crate::media_schema;
use crate::query::{PAGINATION, Param};
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, CollectionMode};
use crate::routes::tmdb::{
    MEDIA_PAGE, MEDIA_WINDOW, PAGE, SOURCE_PAGE, has_details, media_kind, media_list, media_page,
    module_models, page, people,
};

/// 登记的路由；`/douban/{doubanid}` 是通配路径，排在最后。
pub fn routes() -> Vec<Route> {
    const ID: &[Param] = &[Param::str("doubanid")];
    const ID_TYPE: &[Param] = &[Param::str("doubanid"), Param::str("type_name")];
    const PERSON: &[Param] = &[Param::int("person_id")];
    const TOKEN: Guard = Guard::Token;
    vec![
        route(
            Method::GET,
            "/douban/person/{person_id}",
            TOKEN,
            &[],
            get(person),
        )
        .path_params(PERSON),
        route(
            Method::GET,
            "/douban/person/credits/{person_id}",
            TOKEN,
            PAGE,
            get(person_credits),
        )
        .path_params(PERSON)
        .collection(SOURCE_PAGE),
        route(
            Method::GET,
            "/douban/credits/{doubanid}/{type_name}",
            TOKEN,
            PAGINATION,
            get(credits),
        )
        .path_params(ID_TYPE)
        .collection(CollectionMode::Optional),
        route(
            Method::GET,
            "/douban/recommend/{doubanid}/{type_name}",
            TOKEN,
            MEDIA_WINDOW,
            get(recommend),
        )
        .path_params(ID_TYPE)
        .collection(MEDIA_PAGE),
        route(Method::GET, "/douban/{doubanid}", TOKEN, &[], get(detail)).path_params(ID),
    ]
}

/// 路径里的豆瓣编号；Python 先解码再按 `/` 分段，含 `/` 的编号匹配不到路由。
fn douban_id(ctx: &Ctx) -> Result<&str, ApiError> {
    ctx.path
        .str("doubanid")
        .filter(|id| !id.contains('/'))
        .ok_or_else(|| ApiError::not_found("Not Found"))
}

/// `GET /douban/person/{person_id}`：查不到时只有来源；查询失败或条目不符合模型时 `data` 为 `null`。
async fn person(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let chain = state.media_chain()?;
    let person_id = ctx.path.int("person_id").unwrap_or_default();
    let person = chain.douban_person(person_id).await.and_then(|person| {
        let model = media_schema::person(&person);
        module_models(&chain, DOUBAN_MODULE, "async_douban_person_detail", model)
    });
    Ok(response::ok(person.unwrap_or_default()))
}

/// `GET /douban/person/credits/{person_id}`。
async fn person_credits(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let chain = state.media_chain()?;
    let person_id = ctx.path.int("person_id").unwrap_or_default();
    let medias = chain.douban_person_credits(person_id, page(&ctx)).await;
    media_list(&ctx, SOURCE_PAGE, &medias)
}

/// `GET /douban/credits/{doubanid}/{type_name}`：查询失败时 `data` 为 `null`，没有数量响应头。
async fn credits(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let douban_id = douban_id(&ctx)?;
    let kind = media_kind(&ctx)?;
    let persons = if has_details(kind) {
        let chain = state.media_chain()?;
        let persons = chain.douban_credits(kind, douban_id).await;
        let method = RecognitionChain::douban_credits_method(kind);
        persons.and_then(|persons| people(&chain, DOUBAN_MODULE, method, &persons))
    } else {
        Some(Vec::new())
    };
    Ok(match persons {
        Some(persons) => response::collection(&ctx.query, CollectionMode::Optional, persons, None),
        None => response::ok(Value::Null),
    })
}

/// `GET /douban/recommend/{doubanid}/{type_name}`。
async fn recommend(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let douban_id = douban_id(&ctx)?;
    let kind = media_kind(&ctx)?;
    let medias = if has_details(kind) {
        state.media_chain()?.douban_recommend(kind, douban_id).await
    } else {
        Vec::new()
    };
    media_page(&ctx, &medias)
}

/// `GET /douban/{doubanid}`：查不到时返回空的媒体信息。
async fn detail(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let douban_id = douban_id(&ctx)?;
    let media = state
        .media_chain()?
        .douban_info(douban_id)
        .await
        .map_err(|error| ApiError::internal(&error))?;
    let media = match media {
        Some(media) => media_schema::media(&media)
            .map_err(|error| ApiError::internal(&format!("响应模型校验失败：{error}")))?,
        None => media_schema::empty_media(),
    };
    Ok(response::ok(media))
}
