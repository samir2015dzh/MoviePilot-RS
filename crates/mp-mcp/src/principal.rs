//! 调用主体与受限个人密钥的可见范围（Python `McpAccessPrincipal`、`_is_operation_visible_for_principal`）。

use mp_auth::mcpkey;
use mp_auth::store::UserRecord;
use mp_authorization::authorize_web_operation;
use serde_json::Value;

use crate::catalog::{self, Tier};
use crate::host::Narrowed;

/// 通过认证的调用主体。
#[derive(Debug, Clone)]
pub enum Principal {
    /// 全局 `API_TOKEN`，管理员级集成
    Admin,
    /// 个人 MCP 密钥
    Key(Box<KeyPrincipal>),
}

/// 个人密钥主体。
#[derive(Debug, Clone)]
pub struct KeyPrincipal {
    /// 认证时读取的账号
    pub user: UserRecord,
    /// 密钥编号
    pub key_id: String,
    /// 是否只读
    pub read_only: bool,
    /// 权限分类子集
    pub scopes: Option<Vec<String>>,
    /// 操作白名单
    pub operations: Option<Vec<String>>,
}

impl KeyPrincipal {
    /// 密钥约束与账号权限的交集。
    #[must_use]
    pub fn narrow(&self, user: &UserRecord) -> Narrowed {
        let (is_superuser, permissions) = mcpkey::effective_mcp_permissions(
            user.is_superuser,
            user.permissions.as_ref(),
            self.read_only,
            self.scopes.as_deref(),
        );
        Narrowed {
            is_superuser,
            permissions,
        }
    }

    /// 操作白名单是否放行。
    #[must_use]
    pub fn allows(&self, operation_id: &str) -> bool {
        mcpkey::allows_operation(self.operations.as_deref(), operation_id)
    }

    /// 只读模式或操作白名单是否必然拒绝，与请求参数无关。
    #[must_use]
    pub fn denies(&self, operation: &catalog::Operation) -> bool {
        (self.read_only && operation.tier != Tier::Read) || !self.allows(&operation.id)
    }

    fn is_restricted(&self) -> bool {
        !self.narrow(&self.user).is_superuser
            || self
                .operations
                .as_ref()
                .is_some_and(|list| !list.is_empty())
    }
}

impl Principal {
    /// 受限的个人密钥：非管理员、经密钥降权或声明了操作白名单。
    #[must_use]
    pub fn restricted(&self) -> Option<&KeyPrincipal> {
        match self {
            Self::Key(key) if key.is_restricted() => Some(key),
            _ => None,
        }
    }

    /// 个人密钥主体。
    #[must_use]
    pub fn key(&self) -> Option<&KeyPrincipal> {
        match self {
            Self::Key(key) => Some(key),
            Self::Admin => None,
        }
    }

    /// 确认令牌绑定的主体标识；个人密钥按密钥区分，管理员集成共用一个。
    #[must_use]
    pub fn confirmation_key(&self) -> String {
        match self {
            Self::Key(key) => format!("user_key:{}", key.key_id),
            Self::Admin => "admin_integration".to_owned(),
        }
    }
}

/// 受限密钥能看到的操作判断。
pub fn visibility(key: &KeyPrincipal) -> impl Fn(&str) -> bool {
    let narrowed = key.narrow(&key.user);
    let permissions = Value::Object(narrowed.permissions);
    move |operation_id| {
        catalog::find(operation_id).is_some_and(|operation| {
            !key.denies(operation)
                && authorize_web_operation(
                    narrowed.is_superuser,
                    Some(&permissions),
                    operation_id,
                    None,
                )
                .is_ok()
        })
    }
}
