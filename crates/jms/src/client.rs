//! JMS API 客户端

use gpui::http_client::{self, HttpClient, http};
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::models::*;

/// 共享的会话状态（跨 `JmsClient::clone` 共享，避免多副本 cookie 分叉）
#[derive(Default, Clone)]
struct SessionState {
    /// 已认证的 jms_sessionid
    session_cookie: Option<String>,
    /// CSRF token(jms_csrftoken)，写操作必须携带 X-CSRFToken 头
    csrf_token: Option<String>,
    /// 组织 ID
    org_id: String,
    /// 登录页下发的 `jms_public_key` cookie 原值（浏览器会随请求回传，
    /// 服务端据此判断是否需要重新生成登录密钥对）
    public_key_cookie: Option<String>,
}

/// 解析资产树相关的节点列表。
///
/// JumpServer 不同版本/网关在不同情况下会返回：
/// - 直接是数组；
/// - `{"data": [...]}` / `{"results": [...]}` 这类包一层的对象；
/// - `{}` 或 `{"detail": "..."}`（无子节点、权限不足、限流等）。
/// 后三种都不应该让整棵树报错，这里统一降级为空列表并记录原始响应。
fn parse_node_list(text: &str) -> Result<Vec<JmsAssetNode>, JmsError> {
    let value: serde_json::Value = match serde_json::from_str(text) {
        Ok(value) => value,
        Err(err) => {
            let preview: String = text.chars().take(200).collect();
            return Err(JmsError::ParseError(format!("{err}（响应: {preview}）")));
        }
    };

    match value {
        serde_json::Value::Array(items) => serde_json::from_value(items.into())
            .map_err(|err| JmsError::ParseError(err.to_string())),
        serde_json::Value::Object(map) => {
            for key in ["data", "results", "children", "tree", "nodes"] {
                if let Some(serde_json::Value::Array(items)) = map.get(key) {
                    return serde_json::from_value(items.clone().into())
                        .map_err(|err| JmsError::ParseError(err.to_string()));
                }
            }
            let preview: String = text.chars().take(200).collect();
            tracing::debug!(
                target: "jms.client",
                body = %preview,
                "资产树接口返回了非列表对象，按空列表处理"
            );
            Ok(Vec::new())
        }
        _ => {
            let preview: String = text.chars().take(200).collect();
            tracing::debug!(
                target: "jms.client",
                body = %preview,
                "资产树接口返回了非预期 JSON，按空列表处理"
            );
            Ok(Vec::new())
        }
    }
}

/// JMS API 客户端
///
/// 采用纯 Web Session 认证:通过 `/core/auth/login/` 表单登录获取**已认证**的
/// `jms_sessionid`,后续资产树、账号列表、connect-token、Koko 全部复用同一 session
/// + `X-CSRFToken`。不再使用 API Bearer token(其返回的是匿名 session,Koko 不认)。
///
/// 会话 cookie/csrf/org 存放在 `Arc<Mutex<..>>` 中，所有 clone 共享同一登录态:
/// 任一副本刷新 cookie，其它副本立即可见;任一副本收到 401，全体标记过期。
#[derive(Clone)]
pub struct JmsClient {
    client: Arc<dyn HttpClient>,
    base_url: String,
    /// 共享会话状态
    session: Arc<std::sync::Mutex<SessionState>>,
    /// 服务端返回 401 时置位，供外部（徽标等）感知会话失效
    expired: Arc<AtomicBool>,
    /// expired 首次置位时触发的回调（用于唤醒 UI 徽标刷新）
    on_expired: Option<Arc<dyn Fn() + Send + Sync>>,
    /// 登录页 RSA 公钥(base64 PEM),用于加密密码（仅登录流程使用，不随会话共享）
    public_key: Option<String>,
    /// 服务端主版本号（由登录页特征推断：3 = 旧版，4/5 = 新版；未知为 `None`）
    server_major: Option<u32>,
    /// 最近一次验证码的 key(captcha_0),提交时回填
    last_captcha_key: Option<String>,
}

impl JmsClient {
    /// 创建新的 JMS 客户端
    pub fn new(base_url: &str, client: Arc<dyn HttpClient>) -> Self {
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            session: Arc::new(std::sync::Mutex::new(SessionState {
                org_id: "00000000-0000-0000-0000-000000000002".to_string(),
                ..Default::default()
            })),
            expired: Arc::new(AtomicBool::new(false)),
            on_expired: None,
            public_key: None,
            server_major: None,
            last_captcha_key: None,
        }
    }

    /// 锁定共享会话状态
    fn lock_session(&self) -> std::sync::MutexGuard<'_, SessionState> {
        self.session.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// 克隆一份当前会话快照（避免跨 await 持锁）
    fn session_snapshot(&self) -> SessionState {
        self.lock_session().clone()
    }

    /// 标记会话失效（首次置位时触发回调）
    fn mark_expired(&self) {
        if !self.expired.swap(true, Ordering::Relaxed) {
            if let Some(cb) = &self.on_expired {
                cb();
            }
        }
    }

    /// 会话是否已失效（服务端返回过 401）
    pub fn is_expired(&self) -> bool {
        self.expired.load(Ordering::Relaxed)
    }

    /// 注册会话失效回调（线程安全，在后台请求线程中触发）
    pub fn set_on_expired(&mut self, cb: Arc<dyn Fn() + Send + Sync>) {
        self.on_expired = Some(cb);
    }

    /// 发送 HTTP 请求，自动处理 Cookie 和会话管理
    async fn request(
        &mut self,
        method: &str,
        url: &str,
        body: Option<&Value>,
    ) -> Result<(u16, String), JmsError> {
        let snapshot = self.session_snapshot();
        let mut builder = http::Request::builder()
            .method(method)
            .uri(url)
            .header("Accept", "application/json");

        // 添加组织 ID
        builder = builder.header("X-JMS-ORG", &snapshot.org_id);

        // 纯 Web Session 认证:携带已认证的 jms_sessionid + csrf cookie
        if let Some(cookie) = &snapshot.session_cookie {
            let cookie_value = Self::build_cookie_header(
                &snapshot.org_id,
                cookie,
                snapshot.csrf_token.as_deref(),
                snapshot.public_key_cookie.as_deref(),
            );
            builder = builder.header("Cookie", &cookie_value);
        }

        // 写操作必须携带 X-CSRFToken,否则 Django 返回 403 CSRF Failed
        if method != "GET" {
            if let Some(ref csrf) = snapshot.csrf_token {
                builder = builder.header("X-CSRFToken", csrf);
                builder = builder.header("Referer", &self.base_url);
            }
        }

        let body_str = if let Some(body) = body {
            let s = serde_json::to_string(body).map_err(|e| JmsError::ParseError(e.to_string()))?;
            builder = builder.header("Content-Type", "application/json");
            s
        } else {
            String::new()
        };

        let request = builder
            .body(http_client::AsyncBody::from(body_str))
            .map_err(|e| JmsError::NetworkError(e.to_string()))?;

        let response = self
            .client
            .send(request)
            .await
            .map_err(|e| JmsError::NetworkError(e.to_string()))?;

        // 提取 session cookie / csrf token——来自 Set-Cookie 响应头
        let cookies = Self::parse_all_cookies(response.headers());
        self.absorb_session_cookies(&cookies);

        let status = response.status().as_u16();

        // 401 → 会话已失效，置位过期标记（供徽标变灰）
        if status == 401 {
            self.mark_expired();
        }

        let mut body = response.into_body();
        let mut bytes = Vec::new();
        use futures::AsyncReadExt;
        body.read_to_end(&mut bytes)
            .await
            .map_err(|e| JmsError::NetworkError(e.to_string()))?;
        let text = String::from_utf8(bytes).map_err(|e| JmsError::ParseError(e.to_string()))?;

        Ok((status, text))
    }

    /// 构造浏览器风格 Cookie 头。
    ///
    /// JumpServer 的 Django 会话以 `sessionid`/`jms_sessionid` 双写跟踪同一登录态，
    /// 只携带其中一个会被服务端判定为另一会话，因此所有请求路径统一双写。
    fn build_cookie_header(
        org_id: &str,
        sid: &str,
        csrf: Option<&str>,
        public_key: Option<&str>,
    ) -> String {
        let mut cookie = format!(
            "jms_sessionid={sid}; sessionid={sid}; X-JMS-ORG={org}; django_language=zh-hans",
            sid = sid,
            org = org_id
        );
        if let Some(csrf) = csrf {
            cookie.push_str(&format!("; jms_csrftoken={csrf}; csrftoken={csrf}"));
        }
        // JumpServer 的 SessionCookieMiddleware 会比对请求里的 jms_public_key 与 session
        // 中记录的当前公钥，缺失时会重新走一遍换钥流程并覆盖 session 私钥。
        // 浏览器会自动回传该 cookie，这里保持一致，避免服务端缓存失效时密码解密失败。
        if let Some(pk) = public_key.filter(|s| !s.is_empty()) {
            cookie.push_str(&format!("; jms_public_key={pk}"));
        }
        cookie
    }

    /// 从解析出的 Cookie 表中回填 session/csrf（`jms_sessionid` 优先，回退 `sessionid`）。
    fn absorb_session_cookies(&mut self, cookies: &std::collections::HashMap<String, String>) {
        let mut state = self.lock_session();
        if let Some(sid) = cookies
            .get("jms_sessionid")
            .or_else(|| cookies.get("sessionid"))
        {
            state.session_cookie = Some(sid.clone());
        }
        if let Some(csrf) = cookies
            .get("jms_csrftoken")
            .or_else(|| cookies.get("csrftoken"))
            .filter(|s| !s.is_empty())
        {
            state.csrf_token = Some(csrf.clone());
        }
        // 服务端换钥后会通过 Set-Cookie 下发新的 jms_public_key，同步更新用于加密的公钥
        let new_public_key = if let Some(pk) = cookies.get("jms_public_key") {
            if pk.is_empty() {
                state.public_key_cookie = None;
                None
            } else {
                state.public_key_cookie = Some(pk.clone());
                Some(pk.clone())
            }
        } else {
            None
        };
        drop(state);
        if let Some(pk) = new_public_key {
            self.public_key = Some(pk);
        } else if cookies.contains_key("jms_public_key") {
            self.public_key = None;
        }
    }

    /// 从 Set-Cookie 字符串中解析 jms_sessionid（生产路径走 `parse_all_cookies` + `absorb_session_cookies`，此函数仅服务单测）
    #[cfg(test)]
    fn parse_session_id(cookie_str: &str) -> Option<String> {
        Self::parse_cookie_value(cookie_str, "jms_sessionid")
            .or_else(|| Self::parse_cookie_value(cookie_str, "sessionid"))
    }

    /// 从 Set-Cookie 字符串中解析指定名称的 cookie 值
    #[cfg(test)]
    fn parse_cookie_value(cookie_str: &str, name: &str) -> Option<String> {
        let prefix = format!("{}=", name);
        for part in cookie_str.split(';') {
            let part = part.trim();
            if let Some(value) = part.strip_prefix(&prefix) {
                if value.is_empty() {
                    return None;
                }
                return Some(Self::normalize_cookie_value(value));
            }
        }
        None
    }

    /// 按浏览器 `document.cookie` 的读取方式规范化 Cookie 值。
    ///
    /// JumpServer 的 `jms_public_key` 可能以 URL 编码、双引号包裹的形式出现在
    /// `Set-Cookie` 中；前端先 `decodeURIComponent`，再移除引号后才交给 RSA。
    fn normalize_cookie_value(value: &str) -> String {
        let decoded = urlencoding::decode(value)
            .map(|value| value.into_owned())
            .unwrap_or_else(|_| value.to_string());
        decoded
            .trim()
            .trim_matches(|ch| ch == '"' || ch == '\'')
            .to_string()
    }

    /// 发送 POST 请求
    async fn post_json(&mut self, url: &str, body: &Value) -> Result<(u16, String), JmsError> {
        self.request("POST", url, Some(body)).await
    }

    /// 发送 GET 请求
    async fn get_json(&mut self, url: &str) -> Result<(u16, String), JmsError> {
        self.request("GET", url, None).await
    }

    /// 设置 session cookie（从认证响应中获取）
    pub fn set_session_cookie(&mut self, cookie: String) {
        self.lock_session().session_cookie = Some(cookie);
    }

    /// 获取 session cookie
    pub fn session_cookie(&self) -> Option<String> {
        self.lock_session().session_cookie.clone()
    }

    /// 获取资产树
    pub async fn get_asset_tree(&mut self) -> Result<Vec<JmsAssetNode>, JmsError> {
        // 优先使用同步全量资产树端点 (/nodes/all-with-assets/tree/)，
        // 一次性获取所有层级节点和资产，保证层级关系与资产完整展示。
        let full_tree_url = format!(
            "{}/api/v1/perms/users/self/nodes/all-with-assets/tree/",
            self.base_url
        );
        if let Ok((status, text)) = self.get_json(&full_tree_url).await {
            if (200..300).contains(&status) {
                if let Ok(nodes) = parse_node_list(&text) {
                    if !nodes.is_empty() {
                        return Ok(nodes);
                    }
                }
            }
        }

        // 回退方案：异步树端点，必须显式携带 assets=1&include_assets=1，否则服务端默认不返回任何资产
        let url = format!(
            "{}/api/v1/perms/users/self/nodes/children-with-assets/tree/?assets=1&include_assets=1&assets_limit=1000",
            self.base_url
        );
        let (status, text) = self.get_json(&url).await?;

        if (200..300).contains(&status) {
            parse_node_list(&text)
        } else {
            Err(JmsError::ApiError(format!("获取资产树失败: {}", text)))
        }
    }

    /// 懒加载：获取指定节点 key 下的子节点（含资产）
    ///
    /// JumpServer 树是懒加载的，点击节点时通过 `?key=<node_key>` 获取该节点的直接子节点。
    /// 必须携带 `assets=1&include_assets=1`，否则服务端默认过滤掉资产。
    pub async fn get_node_children(
        &mut self,
        node_key: &str,
    ) -> Result<Vec<JmsAssetNode>, JmsError> {
        let url = format!(
            "{}/api/v1/perms/users/self/nodes/children-with-assets/tree/?key={}&assets=1&include_assets=1&assets_limit=1000",
            self.base_url, node_key
        );
        let (status, text) = self.get_json(&url).await?;

        if (200..300).contains(&status) {
            parse_node_list(&text)
        } else {
            Err(JmsError::ApiError(format!("获取子节点失败: {}", text)))
        }
    }

    /// 按关键字搜索资产(服务端搜索,返回扁平的资产节点列表)
    ///
    /// 资产树是懒加载的,客户端只持有已展开的部分,因此搜索走服务端
    /// `/api/v1/perms/users/self/assets/tree/?search=<keyword>` 端点,
    /// 直接返回匹配的资产叶子节点(与 nodes 树端点不同,后者忽略 search 参数)。
    pub async fn search_assets(&mut self, keyword: &str) -> Result<Vec<JmsAssetNode>, JmsError> {
        let encoded = urlencoding::encode(keyword);
        let url = format!(
            "{}/api/v1/perms/users/self/assets/tree/?search={}",
            self.base_url, encoded
        );
        let (status, text) = self.get_json(&url).await?;

        if (200..300).contains(&status) {
            let nodes = parse_node_list(&text)?;
            // 仅保留资产叶子节点(过滤目录节点)
            let assets = nodes
                .into_iter()
                .filter(|n| {
                    n.meta
                        .as_ref()
                        .map(|m| m.node_type == "asset")
                        .unwrap_or(false)
                })
                .collect();
            Ok(assets)
        } else {
            Err(JmsError::ApiError(format!("搜索资产失败: {}", text)))
        }
    }

    /// 获取资产关联的账号列表
    pub async fn list_asset_accounts(
        &mut self,
        asset_id: &str,
    ) -> Result<Vec<JmsAssetAccount>, JmsError> {
        // 不同 JumpServer 版本的账号接口路径不同;单个 404 不能中断后续探测。
        let candidates = [
            format!(
                "{}/api/v1/perms/users/self/assets/{}/",
                self.base_url, asset_id
            ),
            format!("{}/api/v1/assets/assets/{}/", self.base_url, asset_id),
            format!(
                "{}/api/v1/assets/accounts/?asset={}",
                self.base_url, asset_id
            ),
            format!(
                "{}/api/v1/accounts/accounts/?asset={}",
                self.base_url, asset_id
            ),
            format!(
                "{}/api/v1/accounts/assets/{}/accounts/",
                self.base_url, asset_id
            ),
            format!(
                "{}/api/v1/perms/users/self/assets/{}/accounts/",
                self.base_url, asset_id
            ),
        ];
        let mut last_error = None;

        for url in &candidates {
            match self.get_json(url).await {
                Ok((status, text)) => {
                    if (200..300).contains(&status) {
                        // 1. 尝试直接作为数组解析: [ { ... }, ... ]
                        if let Ok(accounts) = serde_json::from_str::<Vec<JmsAssetAccount>>(&text) {
                            if !accounts.is_empty() {
                                return Ok(accounts);
                            }
                        }
                        // 2. 尝试从对象字段解析: { "permed_accounts": [ ... ] } 或 { "accounts": [ ... ] }
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                            if let Some(arr) =
                                val.get("permed_accounts").or_else(|| val.get("accounts"))
                            {
                                if let Ok(accounts) =
                                    serde_json::from_value::<Vec<JmsAssetAccount>>(arr.clone())
                                {
                                    if !accounts.is_empty() {
                                        return Ok(accounts);
                                    }
                                }
                            }
                        }
                        last_error = Some("接口未包含有效账号".to_string());
                    } else {
                        last_error = Some(format!("status={status}"));
                    }
                }
                Err(e) => {
                    last_error = Some(e.to_string());
                }
            }
        }

        Err(JmsError::ApiError(format!(
            "无法获取账号列表，已探测所有候选接口: {}",
            last_error.unwrap_or_else(|| "没有可用响应".to_string())
        )))
    }

    /// 申请指定协议/连接方式的 connect token（SFTP 用 `sftp` + `web_sftp`）。
    pub async fn create_connect_token_for(
        &mut self,
        asset_id: &str,
        account: &str,
        protocol: &str,
        connect_method: &str,
    ) -> Result<JmsConnectToken, JmsError> {
        self.create_token_with_fallback(asset_id, account, protocol, connect_method)
            .await
    }

    async fn raw_create_connect_token_with(
        &mut self,
        asset_id: &str,
        account: &str,
        protocol: &str,
        connect_method: &str,
    ) -> Result<JmsConnectToken, JmsError> {
        // JumpServer v4/v5: POST /api/v1/authentication/connection-token/
        let url = format!("{}/api/v1/authentication/connection-token/", self.base_url);

        let body = serde_json::json!({
            "asset": asset_id,
            "account": account,
            "protocol": protocol,
            "input_username": account,
            "input_secret": "",
            "connect_method": connect_method,
            "connect_options": {
                "charset": "default",
                "disableautohash": false,
                "resolution": "auto",
                "backspaceAsCtrlH": false,
                "appletConnectMethod": "web",
                "reusable": false
            }
        });
        let (status, text) = self.post_json(&url, &body).await?;

        if (200..300).contains(&status) {
            let token: JmsConnectToken =
                serde_json::from_str(&text).map_err(|e| JmsError::ParseError(e.to_string()))?;
            Ok(token)
        } else {
            Err(JmsError::ApiError(format!("创建连接 token 失败: {}", text)))
        }
    }

    /// 是否为账号标识不被服务端接受（各版本对 `account` 的校验字段不同）。
    fn is_account_invalid(err: &JmsError) -> bool {
        matches!(err, JmsError::ApiError(msg) if msg.contains("perm_account_invalid"))
    }

    /// 根据资产账号列表，为 connect-token 生成候选账号标识。
    ///
    /// JumpServer 各版本最终都用 `Account.alias` 匹配：
    /// - v3：alias == 账号名（`Account.alias` 返回 `name`）
    /// - v4/v5：alias == 账号 ID（`Account.alias` 返回 `str(id)`）
    /// - 虚拟账号：alias == `@INPUT` / `@USER` 等特殊用户名
    ///
    /// 因此优先尝试 alias，再用名称、用户名、ID 兜底。
    fn account_token_candidates(accounts: &[JmsAssetAccount], account: &str) -> Vec<String> {
        let Some(target) = accounts.iter().find(|a| {
            a.id == account || a.alias == account || a.name == account || a.username == account
        }) else {
            return Vec::new();
        };

        let mut candidates = Vec::new();
        for candidate in [&target.alias, &target.name, &target.username, &target.id] {
            if candidate.is_empty() || candidate.as_str() == account {
                continue;
            }
            if !candidates
                .iter()
                .any(|c: &String| c.as_str() == candidate.as_str())
            {
                candidates.push(candidate.clone());
            }
        }
        candidates
    }

    /// 创建 connect token，账号标识被拒时自动在 ID/名称/用户名/alias 之间重试。
    async fn create_token_with_fallback(
        &mut self,
        asset_id: &str,
        account: &str,
        protocol: &str,
        connect_method: &str,
    ) -> Result<JmsConnectToken, JmsError> {
        let first = self
            .raw_create_connect_token_with(asset_id, account, protocol, connect_method)
            .await;
        let first_err = match first {
            Ok(token) => return Ok(token),
            Err(err) if Self::is_account_invalid(&err) => err,
            Err(err) => return Err(err),
        };

        let accounts = self.list_asset_accounts(asset_id).await.unwrap_or_default();
        let mut last_err = first_err;
        for candidate in Self::account_token_candidates(&accounts, account) {
            tracing::info!(
                "账号标识 '{}' 不被服务端接受，改用 '{}' 重试创建连接 token",
                account,
                candidate
            );
            match self
                .raw_create_connect_token_with(asset_id, &candidate, protocol, connect_method)
                .await
            {
                Ok(token) => return Ok(token),
                Err(err) if Self::is_account_invalid(&err) => last_err = err,
                Err(err) => return Err(err),
            }
        }
        Err(last_err)
    }

    /// 创建 Koko 连接 token（用于 WebSocket 终端）
    ///
    /// `account` 可以是账号 ID、账号名、用户名或 alias。服务端各版本校验的标识不同
    /// （v3 校验账号名，v4/v5 校验账号 ID），遇到 `perm_account_invalid` 时会自动
    /// 查询资产账号列表并在这些标识之间转换重试。
    pub async fn create_connect_token(
        &mut self,
        asset_id: &str,
        account: &str,
    ) -> Result<JmsConnectToken, JmsError> {
        self.create_token_with_fallback(asset_id, account, "ssh", "web_cli")
            .await
    }

    /// 请求 Koko connect-ticket 临时连接凭证（JumpServer v5 使用）
    pub async fn create_koko_ticket(&mut self, token_id: &str) -> Option<String> {
        let url = format!(
            "{}/koko/api/connect-ticket/",
            self.base_url.trim_end_matches('/')
        );
        let org_id = self.org_id();
        let body = serde_json::json!({
            "token_id": token_id,
            "org_id": org_id,
        });
        match self.post_json(&url, &body).await {
            Ok((status, text)) if (200..300).contains(&status) => {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                    if let Some(ticket) = val.get("ticket").and_then(|v| v.as_str()) {
                        tracing::info!("获取 Koko connect-ticket 成功");
                        return Some(ticket.to_string());
                    }
                }
                None
            }
            Ok((status, text)) => {
                tracing::info!(
                    "Koko connect-ticket 接口返回 status={} ({})，将尝试直接连接",
                    status,
                    text
                );
                None
            }
            Err(e) => {
                tracing::info!("请求 Koko connect-ticket 接口失败: {}，将尝试直接连接", e);
                None
            }
        }
    }

    /// 通过 JumpServer Web 表单登录获取**已认证**的会话 cookie
    ///
    /// 完整复刻浏览器登录流程:
    /// 1. 首次调用(`refresh=true`)先 GET `/core/auth/login/` 获取 csrf/public_key/匿名 session
    /// 2. POST 表单(密码 RSA+AES 加密),携带可选验证码/MFA
    /// 3. 返回 [`WebLoginResult`] 区分成功/需验证码/需 MFA/失败
    ///
    /// 成功后 `jms_sessionid` 被标记为已认证,可用于资产树、connect-token、Koko。
    pub async fn web_login(
        &mut self,
        username: &str,
        password: &str,
        captcha_value: Option<&str>,
        otp_code: Option<&str>,
        refresh_page: bool,
    ) -> Result<WebLoginResult, JmsError> {
        let login_url = format!("{}/core/auth/login/", self.base_url);

        // 1. GET 登录页,获取 csrf token、public key、匿名 session
        //    首次登录或显式刷新时执行;带验证码/MFA 重试时复用已有 csrf/session
        let need_page_fetch = refresh_page || self.session_snapshot().session_cookie.is_none();
        if need_page_fetch {
            let (status, text, cookies) = self.raw_get(&login_url).await?;
            if status != 200 {
                return Err(JmsError::ApiError(format!(
                    "获取登录页失败: status={}",
                    status
                )));
            }

            self.absorb_session_cookies(&cookies);
            if self.session_snapshot().csrf_token.is_none() {
                // Cookie 中没有 csrf 时从登录页 HTML 中提取
                let csrf = Self::extract_csrf_from_html(&text);
                if !csrf.is_empty() {
                    self.lock_session().csrf_token = Some(csrf);
                }
            }
            // 公钥与 cookie 已在 absorb_session_cookies 中同步

            // JumpServer v4/v5 的登录页引用 session-encrypt.js，密码密文使用
            // `key::encrypted::password` 分隔符；v3 的 encryptPassword 使用单个 `:`。
            // 以登录页特征判断，避免用错误格式提交导致凭据校验失败。
            self.server_major = Some(Self::detect_server_major(&text));

            // 检查首次加载登录页时是否就已经需要验证码（例如服务端配置了强制验证码或存在失败尝试）
            if captcha_value.is_none() {
                let needs_captcha = text.contains("captcha_0")
                    || text.contains("captcha-field")
                    || (text.contains("captcha-challenge")
                        && !text.contains("no-captcha-challenge"))
                    || text.contains("name=\"captcha\"");
                if needs_captcha {
                    if let Some(info) = Self::parse_captcha_from_html(&text, &self.base_url) {
                        self.last_captcha_key = Some(info.key.clone());
                        let info = self.fill_captcha_image(info).await;
                        return Ok(WebLoginResult::CaptchaRequired { info, error: None });
                    }
                }
            }
        }

        let snapshot = self.session_snapshot();
        let csrf_token = snapshot.csrf_token.unwrap_or_default();
        let public_key = self.public_key.clone().unwrap_or_default();
        let login_session_id = snapshot.session_cookie.unwrap_or_default();

        // 2. 加密密码(RSA+AES 混合,与浏览器 encryptPassword 一致)
        // 浏览器只有在没有公钥时才回退明文。公钥存在但解析失败时继续提交明文，
        // 会让密码校验失败；如果此时启用了验证码，服务端会重新返回验证码页，
        // 表面上就变成了“验证码一直不对”。
        // v3: `key:password`；v4/v5: `key::encrypted::password`
        let separator = if self.server_major == Some(3) {
            ":"
        } else {
            "::encrypted::"
        };
        let encrypted_password = if public_key.trim().is_empty() {
            password.to_string()
        } else {
            Self::encrypt_password_with_public_key(password, &public_key, separator)
                .map_err(|e| JmsError::AuthError(format!("解析 JMS 公钥并加密密码失败: {e}")))?
        };

        // 3. 构造表单
        let mut form_map = serde_json::Map::new();
        form_map.insert("username".to_string(), Value::String(username.to_string()));
        form_map.insert("password".to_string(), Value::String(encrypted_password));
        form_map.insert(
            "csrfmiddlewaretoken".to_string(),
            Value::String(csrf_token.clone()),
        );
        // v3 的前端入口是 `/ui/`；`/luna/` 只在 v4/v5 及开发环境存在
        let next_path = if self.server_major == Some(3) {
            "/ui/"
        } else {
            "/luna/"
        };
        form_map.insert("next".to_string(), Value::String(next_path.to_string()));
        if let Some(value) = captcha_value.filter(|s| !s.is_empty()) {
            // 验证码 key 从最近一次解析的 captcha_info 获取
            if let Some(ref info) = self.last_captcha_key {
                form_map.insert("captcha_0".to_string(), Value::String(info.clone()));
            }
            form_map.insert("captcha_1".to_string(), Value::String(value.to_string()));
        }
        if let Some(code) = otp_code.filter(|s| !s.is_empty()) {
            form_map.insert("otp_code".to_string(), Value::String(code.to_string()));
        }
        let form = Value::Object(form_map);

        let headers = self.build_web_headers(&login_url, &login_session_id, &csrf_token);
        let (status, text, cookies) = self.raw_post_form(&login_url, &form, headers).await?;

        // 更新 session / csrf
        self.absorb_session_cookies(&cookies);

        // 4. 判定结果
        let location = cookies.get("location").cloned().unwrap_or_default();
        tracing::info!(
            target: "jms.client",
            status,
            location = %location,
            captcha_submitted = captcha_value.is_some(),
            "JMS 登录表单提交响应"
        );

        // 302 跳转:逐跳跟随重定向链(POST→guard→mfa/luna),直到落到实页面
        if (300..400).contains(&status) && !location.is_empty() {
            return self.follow_login_redirects(&location, otp_code).await;
        }

        // 200:仍在登录/MFA 页,按响应体判定
        let captcha_submitted = captcha_value.is_some();
        self.classify_login_page(&text, otp_code, captcha_submitted)
            .await
    }

    /// 跟随登录重定向链(最多若干跳),落到 luna/ui 即成功,落到 MFA/登录页则判定
    async fn follow_login_redirects(
        &mut self,
        first_location: &str,
        otp_code: Option<&str>,
    ) -> Result<WebLoginResult, JmsError> {
        let mut location = first_location.to_string();
        for _ in 0..6 {
            if Self::is_app_entry_location(&location) {
                if let Some(sid) = self.session_snapshot().session_cookie {
                    return Ok(WebLoginResult::Success { session_id: sid });
                }
            }
            let next_url = Self::absolute_url(&self.base_url, &location);
            let (status, body, cookies) = self.raw_get(&next_url).await?;
            self.absorb_session_cookies(&cookies);

            // 继续重定向
            if (300..400).contains(&status) {
                if let Some(loc) = cookies.get("location") {
                    if Self::is_app_entry_location(loc) {
                        if let Some(sid) = self.session_snapshot().session_cookie {
                            return Ok(WebLoginResult::Success { session_id: sid });
                        }
                    }
                    location = loc.clone();
                    continue;
                }
            }

            // 200:已到实页面(MFA 页 / 登录页),按内容判定
            if Self::is_app_entry_location(&next_url) {
                if let Some(sid) = self.session_snapshot().session_cookie {
                    return Ok(WebLoginResult::Success { session_id: sid });
                }
            }
            return Box::pin(self.classify_login_page(&body, otp_code, false)).await;
        }
        Err(JmsError::AuthError("登录重定向次数过多".to_string()))
    }

    /// 判断 Location/URL 是否指向登录后的应用入口（`/ui/` 或 `/luna/`）。
    ///
    /// 不能直接用子串匹配：未认证时服务端会跳回
    /// `/core/auth/login/?next=/ui/`，其中查询参数也包含 `/ui`，会被误判为登录成功。
    fn is_app_entry_location(location: &str) -> bool {
        let rest = if let Some(idx) = location.find("://") {
            let after_scheme = &location[idx + 3..];
            match after_scheme.find('/') {
                Some(slash) => &after_scheme[slash..],
                None => return false,
            }
        } else {
            location
        };
        let path = rest.split(['?', '#']).next().unwrap_or("");
        path == "/ui"
            || path.starts_with("/ui/")
            || path == "/luna"
            || path.starts_with("/luna/")
    }

    /// 根据登录/MFA 页面 HTML 判定下一步(验证码 / MFA / 成功 / 失败)
    async fn classify_login_page(
        &mut self,
        text: &str,
        otp_code: Option<&str>,
        captcha_submitted: bool,
    ) -> Result<WebLoginResult, JmsError> {
        let still_login_page = text.contains("login-form") || text.contains("id=\"login-form\"");
        let needs_captcha = text.contains("captcha_0")
            || text.contains("captcha-field")
            || (text.contains("captcha-challenge") && !text.contains("no-captcha-challenge"))
            || text.contains("name=\"captcha\"");
        let needs_mfa = text.contains("name=\"otp_code\"")
            || text.contains("mfa-form")
            || text.contains("id=\"otp_code\"")
            || text.contains("mfa-select")
            || text.contains("name=\"mfa_type\"")
            || text.contains("/core/auth/login/mfa")
            || text.contains("/core/auth/mfa");
        let err_msg = Self::extract_login_error(text);

        // 既不是登录页也不是 MFA 页 → 已认证成功
        if !still_login_page && !needs_mfa {
            if let Some(sid) = self.session_snapshot().session_cookie {
                return Ok(WebLoginResult::Success { session_id: sid });
            }
        }

        // MFA 优先（若在 MFA 页）
        if needs_mfa {
            if let Some(code) = otp_code.filter(|s| !s.is_empty()) {
                return Box::pin(self.submit_mfa(text, code)).await;
            }
            if let Some(ref err) = err_msg {
                tracing::info!(target: "jms.client", error = %err, "JMS MFA 页返回错误提示");
            }
            return Ok(WebLoginResult::MfaRequired { error: err_msg });
        }

        // 检查是否有错误信息
        if let Some(ref err) = err_msg {
            tracing::info!(target: "jms.client", error = %err, "JMS 登录页返回错误提示");
            let err_lower = err.to_lowercase();
            let is_captcha_error = err_lower.contains("验证码")
                || err_lower.contains("captcha")
                || err_lower.contains("verification code")
                || err_lower.contains("security code");

            // 如果是凭据错误（如用户名或密码错误、账户被锁定等），直接返回认证失败，
            // 避免掩盖真实错误导致无限要求用户输入验证码
            if !is_captcha_error {
                return Err(JmsError::AuthError(err.clone()));
            }

            // 如果是验证码错误，解析新验证码并携带错误提示返回
            if needs_captcha {
                if let Some(info) = Self::parse_captcha_from_html(text, &self.base_url) {
                    self.last_captcha_key = Some(info.key.clone());
                    let info = self.fill_captcha_image(info).await;
                    return Ok(WebLoginResult::CaptchaRequired {
                        info,
                        error: Some(err.clone()),
                    });
                }
            }
        }

        // 需要验证码（如首次需要验证码，或者提交验证码后服务端未明确给出文本错误但重新给出了验证码）
        if needs_captcha {
            if let Some(info) = Self::parse_captcha_from_html(text, &self.base_url) {
                self.last_captcha_key = Some(info.key.clone());
                let info = self.fill_captcha_image(info).await;
                let error = if captcha_submitted {
                    Some(err_msg.unwrap_or_else(|| "验证码无效或已过期，请重新输入".to_string()))
                } else {
                    None
                };
                return Ok(WebLoginResult::CaptchaRequired { info, error });
            }
        }

        Err(JmsError::AuthError(
            err_msg.unwrap_or_else(|| "Web 登录失败".to_string()),
        ))
    }

    /// 在 MFA 页提交 OTP 验证码(由 UI 在 MfaRequired 后调用)
    ///
    /// 先 GET MFA 页拿到最新 csrf,再 POST `code`+`mfa_type`。
    pub async fn submit_mfa_code(&mut self, code: &str) -> Result<WebLoginResult, JmsError> {
        let mfa_url = format!("{}/core/auth/login/mfa/", self.base_url);
        let (status, page, cookies) = self.raw_get(&mfa_url).await?;
        self.absorb_session_cookies(&cookies);
        // 会话失效时 MFA 页会 302 回 guard/登录页；此时不能把空响应体当成登录成功
        if (300..400).contains(&status) {
            if let Some(location) = cookies.get("location").filter(|s| !s.is_empty()) {
                let location = location.clone();
                return self.follow_login_redirects(&location, Some(code)).await;
            }
        }
        // 若已被打回登录页/已认证,交给通用判定
        if !page.contains("mfa_type") && !page.contains("mfa-select") {
            return self.classify_login_page(&page, Some(code), false).await;
        }
        self.submit_mfa(&page, code).await
    }

    /// 在 MFA 页提交 OTP 验证码(POST /core/auth/login/mfa/)
    async fn submit_mfa(
        &mut self,
        mfa_page_html: &str,
        code: &str,
    ) -> Result<WebLoginResult, JmsError> {
        let mfa_url = format!("{}/core/auth/login/mfa/", self.base_url);
        let csrf = {
            let from_page = Self::extract_csrf_from_html(mfa_page_html);
            if from_page.is_empty() {
                self.session_snapshot().csrf_token.unwrap_or_default()
            } else {
                self.lock_session().csrf_token = Some(from_page.clone());
                from_page
            }
        };

        let mut form_map = serde_json::Map::new();
        form_map.insert(
            "csrfmiddlewaretoken".to_string(),
            Value::String(csrf.clone()),
        );
        form_map.insert("mfa_type".to_string(), Value::String("otp".to_string()));
        form_map.insert("code".to_string(), Value::String(code.to_string()));
        let form = Value::Object(form_map);

        let session_snapshot = self.session_snapshot();
        let session_id = session_snapshot.session_cookie.unwrap_or_default();
        let headers = self.build_web_headers(&mfa_url, &session_id, &csrf);

        let (status, text, cookies) = self.raw_post_form(&mfa_url, &form, headers).await?;
        self.absorb_session_cookies(&cookies);

        // MFA 成功 → 302 到 guard/luna,跟随重定向链
        let location = cookies.get("location").cloned().unwrap_or_default();
        if (300..400).contains(&status) && !location.is_empty() {
            return Box::pin(self.follow_login_redirects(&location, None)).await;
        }
        // 200:可能 OTP 错误,仍在 MFA 页
        Box::pin(self.classify_login_page(&text, None, false)).await
    }

    /// 刷新验证码,返回新的验证码图片信息
    pub async fn refresh_captcha(&mut self) -> Result<CaptchaInfo, JmsError> {
        let refresh_url = format!(
            "{}/core/auth/captcha/refresh/",
            self.base_url.trim_end_matches('/')
        );
        let login_url = format!("{}/core/auth/login/", self.base_url.trim_end_matches('/'));

        // 优先通过标准 AJAX 刷新端点获取验证码
        let mut builder = http::Request::builder()
            .method("GET")
            .uri(&refresh_url)
            .header("Accept", "application/json, text/javascript, */*; q=0.01")
            .header("X-Requested-With", "XMLHttpRequest")
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
            )
            .header("Referer", &login_url);

        let snapshot = self.session_snapshot();
        if let Some(csrf) = &snapshot.csrf_token {
            builder = builder.header("X-CSRFToken", csrf);
        }
        if let Some(sid) = &snapshot.session_cookie {
            let cookie = Self::build_cookie_header(
                &snapshot.org_id,
                sid,
                snapshot.csrf_token.as_deref(),
                snapshot.public_key_cookie.as_deref(),
            );
            builder = builder.header("Cookie", cookie);
        }
        builder = builder.extension(http_client::RedirectPolicy::NoFollow);

        if let Ok(request) = builder.body(http_client::AsyncBody::from(String::new())) {
            if let Ok(response) = self.client.send(request).await {
                let status = response.status().as_u16();
                if status == 200 {
                    let cookies = Self::parse_all_cookies(response.headers());
                    self.absorb_session_cookies(&cookies);

                    let body = response.into_body();
                    if let Ok(text) = Self::read_body_to_string(body).await {
                        if let Ok(json) = serde_json::from_str::<Value>(&text) {
                            let key = json
                                .get("key")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default()
                                .to_string();
                            let image_url_raw = json
                                .get("image_url")
                                .and_then(|v| v.as_str())
                                .unwrap_or_default();
                            if !key.is_empty() {
                                let image_url = if image_url_raw.is_empty() {
                                    format!(
                                        "{}/core/auth/captcha/image/{}/",
                                        self.base_url.trim_end_matches('/'),
                                        key
                                    )
                                } else {
                                    Self::absolute_url(&self.base_url, image_url_raw)
                                };
                                self.last_captcha_key = Some(key.clone());
                                let info = CaptchaInfo {
                                    key,
                                    image_url,
                                    image_data: None,
                                    image_mime: None,
                                };
                                let info = self.fill_captcha_image(info).await;
                                if info.image_data.is_some() {
                                    return Ok(info);
                                }
                            }
                        }
                    }
                }
            }
        }

        // 兜底方案：AJAX refresh 失败时，重新请求登录页获取全新会话与验证码
        tracing::info!("AJAX 刷新验证码未成功，回退到重新请求登录页获取验证码");
        let (status, text, cookies) = self.raw_get(&login_url).await?;
        if status != 200 {
            return Err(JmsError::ApiError(format!(
                "获取登录页刷新验证码失败: status={}",
                status
            )));
        }
        self.absorb_session_cookies(&cookies);

        if let Some(info) = Self::parse_captcha_from_html(&text, &self.base_url) {
            self.last_captcha_key = Some(info.key.clone());
            let info = self.fill_captcha_image(info).await;
            return Ok(info);
        }

        Err(JmsError::ApiError("登录页未找到有效验证码".to_string()))
    }

    /// 下载验证码图片字节填充进 CaptchaInfo
    async fn fill_captcha_image(&mut self, mut info: CaptchaInfo) -> CaptchaInfo {
        if info.image_url.is_empty() {
            return info;
        }
        match self.raw_get_bytes(&info.image_url).await {
            Ok((bytes, mime)) => {
                info.image_data = Some(bytes);
                info.image_mime = mime;
            }
            Err(_) => {}
        }
        info
    }

    /// 从登录页 HTML 解析验证码 key 和图片地址
    fn parse_captcha_from_html(html: &str, base_url: &str) -> Option<CaptchaInfo> {
        // 匹配 name="captcha_0" 的 input 标签提取 key，兼容 value 在 name 前或后
        let key_re = regex::Regex::new(
            r#"(?:name=['"]captcha_0['"][^>]*value=['"]([^'"]+)['"]|value=['"]([^'"]+)['"][^>]*name=['"]captcha_0['"])"#,
        )
        .ok()?;
        let key = key_re
            .captures(html)
            .and_then(|c| c.get(1).or_else(|| c.get(2)))
            .map(|m| m.as_str().to_string())?;

        // 匹配验证码图片 URL，若未匹配到则按 JumpServer 路由规则默认构造
        let img_re = regex::Regex::new(
            r#"src=['"]([^'"]*(?:/captcha/image/[^'"]+|/core/auth/captcha/image/[^'"]+))['"]"#,
        )
        .ok()?;
        let image_url = img_re
            .captures(html)
            .and_then(|c| c.get(1))
            .map(|m| Self::absolute_url(base_url, m.as_str()))
            .unwrap_or_else(|| {
                format!(
                    "{}/core/auth/captcha/image/{}/",
                    base_url.trim_end_matches('/'),
                    key
                )
            });
        Some(CaptchaInfo {
            key,
            image_url,
            image_data: None,
            image_mime: None,
        })
    }

    /// 把相对 URL 拼成绝对 URL
    fn absolute_url(base_url: &str, path: &str) -> String {
        if path.starts_with("http") {
            path.to_string()
        } else {
            format!("{}{}", base_url.trim_end_matches('/'), path)
        }
    }

    /// 构造 Web 表单提交所需的浏览器风格请求头
    fn build_web_headers(
        &self,
        login_url: &str,
        session_id: &str,
        csrf_token: &str,
    ) -> std::collections::HashMap<String, String> {
        let mut headers = std::collections::HashMap::new();
        let snapshot = self.session_snapshot();
        let cookie_header = Self::build_cookie_header(
            &snapshot.org_id,
            session_id,
            Some(csrf_token),
            snapshot.public_key_cookie.as_deref(),
        );
        headers.insert("Cookie".to_string(), cookie_header);
        headers.insert("Referer".to_string(), login_url.to_string());
        headers.insert("X-CSRFToken".to_string(), csrf_token.to_string());
        headers.insert(
            "Accept".to_string(),
            "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".to_string(),
        );
        headers.insert("Accept-Language".to_string(), "zh-CN,zh;q=0.9".to_string());
        headers.insert("Origin".to_string(), self.base_url.clone());
        headers.insert("Sec-Fetch-Dest".to_string(), "document".to_string());
        headers.insert("Sec-Fetch-Mode".to_string(), "navigate".to_string());
        headers.insert("Sec-Fetch-Site".to_string(), "same-origin".to_string());
        headers.insert("Upgrade-Insecure-Requests".to_string(), "1".to_string());
        headers
    }

    /// 从 HTML 中提取 csrfmiddlewaretoken
    fn extract_csrf_from_html(html: &str) -> String {
        let re =
            regex::Regex::new(r#"name=['\"]csrfmiddlewaretoken['\"]\s+value=['\"]([^'\"]+)['\"]"#)
                .unwrap_or_else(|_| regex::Regex::new(r"never").unwrap());
        re.captures(html)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
            .unwrap_or_default()
    }

    /// 发送 GET 请求并返回所有 Set-Cookie(携带当前 session/csrf cookie)
    async fn raw_get(
        &mut self,
        url: &str,
    ) -> Result<(u16, String, std::collections::HashMap<String, String>), JmsError> {
        let mut builder = http::Request::builder()
            .method("GET")
            .uri(url)
            .header(
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
            );

        // 携带当前会话 cookie,否则 guard/MFA 等中间页会判定未认证并打回登录
        let snapshot = self.session_snapshot();
        if let Some(sid) = &snapshot.session_cookie {
            let cookie = Self::build_cookie_header(
                &snapshot.org_id,
                sid,
                snapshot.csrf_token.as_deref(),
                snapshot.public_key_cookie.as_deref(),
            );
            builder = builder.header("Cookie", cookie);
        }
        // 中间跳转页同样不自动跟随,便于逐跳读取 Set-Cookie
        builder = builder.extension(http_client::RedirectPolicy::NoFollow);

        let request = builder
            .body(http_client::AsyncBody::from(String::new()))
            .map_err(|e| JmsError::NetworkError(e.to_string()))?;

        let response = self
            .client
            .send(request)
            .await
            .map_err(|e| JmsError::NetworkError(format!("GET {} 失败: {}", url, e)))?;

        let status = response.status().as_u16();
        let mut cookies = Self::parse_all_cookies(response.headers());
        if let Some(loc) = response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
        {
            cookies.insert("location".to_string(), loc.to_string());
        }
        let body = response.into_body();
        let text = Self::read_body_to_string(body).await?;
        Ok((status, text, cookies))
    }

    /// 发送 GET 请求并返回原始字节 + Content-Type(用于下载验证码图片)
    async fn raw_get_bytes(&mut self, url: &str) -> Result<(Vec<u8>, Option<String>), JmsError> {
        let login_url = format!("{}/core/auth/login/", self.base_url.trim_end_matches('/'));
        let mut builder = http::Request::builder()
            .method("GET")
            .uri(url)
            .header(
                "Accept",
                "image/avif,image/webp,image/apng,image/*,*/*;q=0.8",
            )
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
            )
            .header("Referer", &login_url);
        let snapshot = self.session_snapshot();
        if let Some(sid) = &snapshot.session_cookie {
            let cookie = Self::build_cookie_header(
                &snapshot.org_id,
                sid,
                snapshot.csrf_token.as_deref(),
                snapshot.public_key_cookie.as_deref(),
            );
            builder = builder.header("Cookie", cookie);
        }
        let request = builder
            .body(http_client::AsyncBody::from(String::new()))
            .map_err(|e| JmsError::NetworkError(e.to_string()))?;

        let response = self
            .client
            .send(request)
            .await
            .map_err(|e| JmsError::NetworkError(format!("GET {} 失败: {}", url, e)))?;

        let status = response.status().as_u16();
        if status != 200 {
            return Err(JmsError::ApiError(format!(
                "下载图片失败: status={}",
                status
            )));
        }

        let mime = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let mut body = response.into_body();
        let mut bytes = Vec::new();
        use futures::AsyncReadExt;
        body.read_to_end(&mut bytes)
            .await
            .map_err(|e| JmsError::NetworkError(e.to_string()))?;
        Ok((bytes, mime))
    }

    async fn raw_post_form(
        &mut self,
        url: &str,
        form: &Value,
        extra_headers: std::collections::HashMap<String, String>,
    ) -> Result<(u16, String, std::collections::HashMap<String, String>), JmsError> {
        // 将 JSON object 转为 urlencoded
        let body_str = form
            .as_object()
            .map(|obj| {
                obj.iter()
                    .map(|(k, v)| {
                        format!(
                            "{}={}",
                            urlencoding::encode(k),
                            urlencoding::encode(v.as_str().unwrap_or(""))
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("&")
            })
            .unwrap_or_default();

        let mut builder = http::Request::builder()
            .method("POST")
            .uri(url)
            .header(
                "Accept",
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
            )
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header(
                "User-Agent",
                "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36",
            );

        for (k, v) in extra_headers {
            builder = builder.header(k, v);
        }

        // 不自动跟随 302:登录成功的「已认证 session」由 302 响应的 Set-Cookie 携带,
        // 若跟随重定向到 /luna/,我们只会读到最终响应,丢失已认证 cookie,导致后续 401。
        builder = builder.extension(http_client::RedirectPolicy::NoFollow);

        let request = builder
            .body(http_client::AsyncBody::from(body_str))
            .map_err(|e| JmsError::NetworkError(e.to_string()))?;

        let response = self
            .client
            .send(request)
            .await
            .map_err(|e| JmsError::NetworkError(format!("POST {} 失败: {}", url, e)))?;

        let status = response.status().as_u16();
        let mut cookies = Self::parse_all_cookies(response.headers());
        // 记录 Location 头,用于判定登录是否成功跳转
        if let Some(loc) = response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
        {
            cookies.insert("location".to_string(), loc.to_string());
        }
        let body = response.into_body();
        let text = Self::read_body_to_string(body).await?;
        Ok((status, text, cookies))
    }

    /// 读取完整响应体
    async fn read_body_to_string<B>(mut body: B) -> Result<String, JmsError>
    where
        B: futures::AsyncReadExt + Unpin,
    {
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes)
            .await
            .map_err(|e| JmsError::NetworkError(e.to_string()))?;
        String::from_utf8(bytes).map_err(|e| JmsError::ParseError(e.to_string()))
    }

    /// 解析所有 Set-Cookie 到 map
    fn parse_all_cookies(headers: &http::HeaderMap) -> std::collections::HashMap<String, String> {
        let mut cookies = std::collections::HashMap::new();
        for (name, value) in headers {
            if name.as_str().eq_ignore_ascii_case("set-cookie") {
                if let Ok(s) = value.to_str() {
                    if let Some((k, v)) = s.split_once('=') {
                        let v = v.split(';').next().unwrap_or("");
                        cookies.insert(k.trim().to_string(), Self::normalize_cookie_value(v));
                    }
                }
            }
        }
        cookies
    }

    /// 从登录页 HTML 中提取错误提示文本
    fn extract_login_error(html: &str) -> Option<String> {
        let patterns = [
            r#"(?s)<div[^>]*class\s*=\s*['"][^'"]*alert[^'"]*['"][^>]*>(.*?)</div>"#,
            r#"(?s)<ul[^>]*class\s*=\s*['"][^'"]*errorlist[^'"]*['"][^>]*>(.*?)</ul>"#,
            r#"(?s)<(?:span|div|p)[^>]*class\s*=\s*['"][^'"]*(?:help-block|invalid-feedback|text-danger|error-message)[^'"]*['"][^>]*>(.*?)</(?:span|div|p)>"#,
        ];

        for pattern in patterns {
            if let Ok(re) = regex::Regex::new(pattern) {
                for caps in re.captures_iter(html) {
                    if let Some(m) = caps.get(1) {
                        if let Some(text) = Self::clean_error_text(m.as_str()) {
                            return Some(text);
                        }
                    }
                }
            }
        }

        // JumpServer v4/v5 登录页把凭据错误/账号锁定提示放在
        // `<div class="login-error red-fonts" role="alert">` 中（alert 只是 role 属性，
        // class 里没有 alert），旧版正则匹配不到，会导致真实错误被吞掉、页面反复要求验证码。
        // 注意模板里同时常驻一个 `hidden` 的 `#login-submit-error` 占位节点，必须跳过。
        if let Ok(re) = regex::Regex::new(
            r#"(?s)<div\b([^>]*class\s*=\s*['"][^'"]*\blogin-error\b[^'"]*['"][^>]*)>(.*?)</div>"#,
        ) {
            let hidden_re = regex::Regex::new(r#"(?:^|\s)hidden(?:\s|=|$)"#).ok();
            for caps in re.captures_iter(html) {
                let attrs = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let attrs_lower = attrs.to_lowercase();
                let is_hidden = attrs_lower.contains("login-submit-error")
                    || hidden_re
                        .as_ref()
                        .map(|r| r.is_match(&attrs_lower))
                        .unwrap_or(false);
                if is_hidden {
                    continue;
                }
                if let Some(text) =
                    Self::clean_error_text(caps.get(2).map(|m| m.as_str()).unwrap_or(""))
                {
                    return Some(text);
                }
            }
        }

        // JumpServer v3/v4 的 MFA 页（login_mfa.html）错误提示为
        // `<p class="red-fonts">{{ form.code.errors.as_text }}</p>`，class 中含 red-fonts
        // 但不含 help-block/alert 等关键字，旧正则匹配不到，导致 OTP 输错后界面无任何提示。
        // 注意 v4/v5 登录页在 DEMO_MODE 下常驻一条 red-fonts 的演示账号提示，需要跳过。
        if let Ok(re) = regex::Regex::new(
            r#"(?s)<(?:span|div|p)\b([^>]*class\s*=\s*['"][^'"]*\bred-fonts\b[^'"]*['"][^>]*)>(.*?)</(?:span|div|p)>"#,
        ) {
            let hidden_re = regex::Regex::new(r#"(?:^|\s)hidden(?:\s|=|$)"#).ok();
            for caps in re.captures_iter(html) {
                let attrs = caps.get(1).map(|m| m.as_str()).unwrap_or("");
                let attrs_lower = attrs.to_lowercase();
                let is_hidden = attrs_lower.contains("login-submit-error")
                    || hidden_re
                        .as_ref()
                        .map(|r| r.is_match(&attrs_lower))
                        .unwrap_or(false);
                if is_hidden {
                    continue;
                }
                let Some(text) =
                    Self::clean_error_text(caps.get(2).map(|m| m.as_str()).unwrap_or(""))
                else {
                    continue;
                };
                let lower = text.to_lowercase();
                if lower.contains("username:") && lower.contains("password:") {
                    continue;
                }
                return Some(text);
            }
        }
        None
    }

    /// 去掉 HTML 标签、解码常见实体并压缩空白，返回可展示的错误文本
    fn clean_error_text(raw: &str) -> Option<String> {
        let s = regex::Regex::new(r"<[^>]+>").unwrap().replace_all(raw, " ");
        let s = s
            .replace("&times;", "")
            .replace("&nbsp;", " ")
            .replace("&quot;", "\"")
            .replace("&apos;", "'")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&");
        let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
        // Django `errors.as_text()` 会带前导 `* `，去掉后展示更干净
        let trimmed = s.trim().trim_start_matches('*').trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    }

    /// 从登录页特征推断服务端主版本号。
    ///
    /// - v4/v5 的登录页引用 `session-encrypt.js`（新密码密文格式）；
    /// - v3 的登录页引用 `jsencrypt.3.3.2.min.js`（旧格式，单个 `:` 分隔符）。
    ///
    /// 无法识别时按 v4/v5 处理，避免对原本可用的新版本产生回归。
    fn detect_server_major(html: &str) -> u32 {
        if html.contains("session-encrypt") {
            4
        } else if html.contains("jsencrypt") {
            3
        } else {
            4
        }
    }

    /// 使用 jms_public_key（PEM RSA 公钥）加密密码
    ///
    /// JumpServer v3/v4/v5 前端均采用 RSA+AES 混合加密:
    /// 1. 生成随机 AES key（不足 16 字节用 0 填充）
    /// 2. 用 RSA 公钥加密 AES key
    /// 3. 用 AES-128-ECB/ZeroPadding 加密密码
    /// 4. 返回 `base64(rsa_encrypted_key)<separator>base64(aes_encrypted_password)`
    ///
    /// 版本差异仅在分隔符：v3 使用单个 `:`，v4/v5 使用 `::encrypted::`。
    fn encrypt_password_with_public_key(
        password: &str,
        public_key_cookie_value: &str,
        separator: &str,
    ) -> anyhow::Result<String> {
        use base64::Engine as _;
        use rsa::pkcs8::DecodePublicKey;
        use rsa::{Pkcs1v15Encrypt, RsaPublicKey};

        let public_key_cookie_value = Self::normalize_cookie_value(public_key_cookie_value);

        // cookie 值通常是 base64(PEM)
        let pem = if public_key_cookie_value.contains("BEGIN PUBLIC KEY")
            || public_key_cookie_value.contains("BEGIN RSA PUBLIC KEY")
        {
            public_key_cookie_value
        } else {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(&public_key_cookie_value)
                .map_err(|e| anyhow::anyhow!("base64 解码 jms_public_key 失败: {e}"))?;
            String::from_utf8(decoded)
                .map_err(|e| anyhow::anyhow!("jms_public_key 解码后不是 UTF-8: {e}"))?
        };

        let public_key = RsaPublicKey::from_public_key_pem(&pem)
            .or_else(|_| {
                use rsa::pkcs1::DecodeRsaPublicKey;
                RsaPublicKey::from_pkcs1_pem(&pem)
            })
            .map_err(|e| anyhow::anyhow!("解析 RSA 公钥失败: {e}"))?;

        // 1. 生成随机 AES key(模拟 JS `(Math.random()+1).toString(36).substring(2)` 行为)
        let aes_key = Self::generate_random_aes_key();

        // 2. RSA 加密 AES key
        let mut rng = rand::thread_rng();
        let encrypted_key = public_key
            .encrypt(&mut rng, Pkcs1v15Encrypt, aes_key.as_bytes())
            .map_err(|e| anyhow::anyhow!("RSA 加密 AES key 失败: {e}"))?;

        // 3. AES-128-ECB ZeroPadding 加密密码
        let encrypted_password = Self::aes128_ecb_zero_padding_encrypt(password, &aes_key)
            .map_err(|e| anyhow::anyhow!("AES 加密密码失败: {e}"))?;

        Ok(format!(
            "{}{}{}",
            base64::engine::general_purpose::STANDARD.encode(encrypted_key),
            separator,
            base64::engine::general_purpose::STANDARD.encode(encrypted_password)
        ))
    }

    /// 生成随机 AES key 字符串(长度 16,可安全填充到 AES-128 key)
    fn generate_random_aes_key() -> String {
        use rand::Rng as _;
        const CHARSET: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
        let mut rng = rand::thread_rng();
        (0..16)
            .map(|_| CHARSET[rng.gen_range(0..CHARSET.len())] as char)
            .collect()
    }

    /// AES-128-ECB ZeroPadding 加密
    fn aes128_ecb_zero_padding_encrypt(plaintext: &str, key: &str) -> anyhow::Result<Vec<u8>> {
        use aes::Aes128;
        use aes::cipher::{BlockEncrypt, KeyInit};

        let key_bytes = Self::fill_key(key);
        let cipher = Aes128::new_from_slice(&key_bytes)
            .map_err(|e| anyhow::anyhow!("AES key 初始化失败: {e}"))?;

        let mut bytes = plaintext.as_bytes().to_vec();
        let rem = bytes.len() % 16;
        if rem != 0 {
            bytes.resize(bytes.len() + (16 - rem), 0u8);
        }

        let mut output = Vec::with_capacity(bytes.len());
        for chunk in bytes.chunks_exact(16) {
            let mut block = aes::cipher::generic_array::GenericArray::clone_from_slice(chunk);
            cipher.encrypt_block(&mut block);
            output.extend_from_slice(&block);
        }
        Ok(output)
    }

    /// 把 UTF-8 key 字符串填充/截断为 16 字节(AES-128)
    fn fill_key(key: &str) -> Vec<u8> {
        const KEY_LEN: usize = 16;
        let key_bytes = key.as_bytes();
        let mut filled = vec![0u8; KEY_LEN];
        let len = key_bytes.len().min(KEY_LEN);
        filled[..len].copy_from_slice(&key_bytes[..len]);
        filled
    }

    /// 获取 JMS 服务器基础地址
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// 推断出的服务端主版本号（3 / 4+，登录前为 `None`）。
    ///
    /// JumpServer v3 与 v4/v5 在 Koko 文件通道上差异较大：v3 只有 elfinder，
    /// 没有 `/koko/ws/sftp/`。SFTP 连接可据此选择通道。
    pub fn server_major(&self) -> Option<u32> {
        self.server_major
    }

    /// 获取组织 ID
    pub fn org_id(&self) -> String {
        self.lock_session().org_id.clone()
    }
}

/// Web 表单登录结果
#[derive(Debug, Clone)]
pub enum WebLoginResult {
    /// 登录成功,获得已认证 session
    Success { session_id: String },
    /// 需要输入图片验证码
    CaptchaRequired {
        info: CaptchaInfo,
        error: Option<String>,
    },
    /// 需要输入 MFA 验证码
    MfaRequired {
        /// 上一次提交的错误提示（如 OTP 验证码错误、mfa_type 不支持）
        error: Option<String>,
    },
}

/// JMS 错误类型
#[derive(Debug, thiserror::Error)]
pub enum JmsError {
    #[error("网络错误: {0}")]
    NetworkError(String),

    #[error("认证失败: {0}")]
    AuthError(String),

    #[error("解析错误: {0}")]
    ParseError(String),

    #[error("API 错误: {0}")]
    ApiError(String),

    #[error("未认证")]
    NotAuthenticated,

    /// 用户主动取消（传输类操作）
    #[error("已取消")]
    Cancelled,
}

#[cfg(test)]
mod tests {
    use super::JmsClient;
    use gpui::http_client::http;

    #[test]
    fn test_detect_server_major() {
        let v5 = r#"<script src="/static/js/session-encrypt.js?v=2"></script>"#;
        assert_eq!(JmsClient::detect_server_major(v5), 4);

        let v3 = r#"<script src="/static/js/plugins/jsencrypt/jsencrypt.3.3.2.min.js"></script>"#;
        assert_eq!(JmsClient::detect_server_major(v3), 3);

        // 无法识别时保持 v4/v5 行为
        assert_eq!(JmsClient::detect_server_major("<html></html>"), 4);
    }

    #[test]
    fn parse_node_list_accepts_wrapped_and_empty_payloads() {
        // 直接数组
        let array = r#"[{"id":"n1","name":"root","title":"root"}]"#;
        assert_eq!(super::parse_node_list(array).unwrap().len(), 1);

        // 包一层 data
        let wrapped = r#"{"data":[{"id":"n1","name":"root","title":"root"}]}"#;
        assert_eq!(super::parse_node_list(wrapped).unwrap().len(), 1);

        // 空对象 / 错误详情 都不应报错
        assert!(super::parse_node_list("{}").unwrap().is_empty());
        assert!(
            super::parse_node_list(r#"{"detail":"未找到。"}"#)
                .unwrap()
                .is_empty()
        );

        // 真正的非法 JSON 仍然报错
        assert!(super::parse_node_list("not json").is_err());
    }

    #[test]
    fn normalizes_browser_cookie_encoding() {
        assert_eq!(
            JmsClient::normalize_cookie_value("%22a%2Bb%2Fc%3D%3D%22"),
            "a+b/c=="
        );
    }

    #[test]
    fn parses_quoted_cookie_value() {
        assert_eq!(
            JmsClient::parse_cookie_value("jms_public_key=\"abc\"; Path=/", "jms_public_key"),
            Some("abc".to_string())
        );
    }

    #[test]
    fn normalizes_set_cookie_values() {
        let mut headers = http::HeaderMap::new();
        headers.append(
            http::header::SET_COOKIE,
            http::HeaderValue::from_static("jms_public_key=%22abc%22; Path=/"),
        );

        assert_eq!(
            JmsClient::parse_all_cookies(&headers).get("jms_public_key"),
            Some(&"abc".to_string())
        );
    }

    #[test]
    fn parses_captcha_from_html_standard_and_reversed() {
        let html_std = r#"<input type="hidden" name="captcha_0" value="key_123"><img src="/core/auth/captcha/image/key_123/" class="captcha">"#;
        let info = JmsClient::parse_captcha_from_html(html_std, "https://jms.example.com").unwrap();
        assert_eq!(info.key, "key_123");
        assert_eq!(
            info.image_url,
            "https://jms.example.com/core/auth/captcha/image/key_123/"
        );

        let html_rev = r#"<input type="hidden" value="key_456" name="captcha_0"><img class="captcha" src="/captcha/image/key_456/">"#;
        let info_rev =
            JmsClient::parse_captcha_from_html(html_rev, "https://jms.example.com").unwrap();
        assert_eq!(info_rev.key, "key_456");
        assert_eq!(
            info_rev.image_url,
            "https://jms.example.com/captcha/image/key_456/"
        );

        let html_no_img = r#"<input type="hidden" name="captcha_0" value="key_789">"#;
        let info_no_img =
            JmsClient::parse_captcha_from_html(html_no_img, "https://jms.example.com").unwrap();
        assert_eq!(info_no_img.key, "key_789");
        assert_eq!(
            info_no_img.image_url,
            "https://jms.example.com/core/auth/captcha/image/key_789/"
        );
    }

    #[test]
    fn parses_session_id_variants() {
        assert_eq!(
            JmsClient::parse_session_id("jms_sessionid=abc12345; Path=/"),
            Some("abc12345".to_string())
        );
        assert_eq!(
            JmsClient::parse_session_id("sessionid=xyz98765; Path=/"),
            Some("xyz98765".to_string())
        );
    }

    #[test]
    fn extracts_login_errors_from_various_formats() {
        let alert_html = r#"<div class="alert alert-danger">用户名或密码错误</div>"#;
        assert_eq!(
            JmsClient::extract_login_error(alert_html),
            Some("用户名或密码错误".to_string())
        );

        let help_block_html = r#"<div class="form-group has-error"><span class="help-block">Verification code is invalid.</span></div>"#;
        assert_eq!(
            JmsClient::extract_login_error(help_block_html),
            Some("Verification code is invalid.".to_string())
        );

        let errorlist_html = r#"<ul class="errorlist"><li>验证码错误</li></ul>"#;
        assert_eq!(
            JmsClient::extract_login_error(errorlist_html),
            Some("验证码错误".to_string())
        );
    }

    #[test]
    fn extracts_login_error_from_v5_login_page() {
        // 真实 v5 凭据错误响应片段：可见的 login-error 节点 + 常驻隐藏的占位节点
        let html = r#"
        <div id="login-submit-error" class="login-error red-fonts" role="alert" hidden>
            Please try again
            <a class="m-l-sm" href="">Reload</a>
        </div>
        <div class="login-error red-fonts" role="alert">
            <div>The username or password you entered is incorrect, please try again. You have 6 more attempt(s) (the account will be temporarily locked for 30 minutes)</div>
        </div>
        "#;
        assert_eq!(
            JmsClient::extract_login_error(html),
            Some(
                "The username or password you entered is incorrect, please try again. You have 6 more attempt(s) (the account will be temporarily locked for 30 minutes)".to_string()
            )
        );

        // 只有隐藏占位节点时不能误报
        let only_hidden = r#"<div id="login-submit-error" class="login-error red-fonts" role="alert" hidden>Please try again <a href="">Reload</a></div>"#;
        assert_eq!(JmsClient::extract_login_error(only_hidden), None);

        // v5 验证码错误仍然通过 help-block 暴露，且应被判为验证码错误
        let captcha_err = r#"<div class="form-group has-error required"></div><div class="help-block">Invalid CAPTCHA</div>"#;
        assert_eq!(
            JmsClient::extract_login_error(captcha_err),
            Some("Invalid CAPTCHA".to_string())
        );
    }

    #[test]
    fn extracts_mfa_error_from_v3_v4_mfa_page() {
        // 官方 v3.10.24 / v4.x 的 login_mfa.html 错误节点（errors.as_text() 带前导 `* `）
        let mfa_page = r#"
        <form class="m-t" role="form" method="post" action="">
            <input type="hidden" name="csrfmiddlewaretoken" value="abc">
            <p class="red-fonts">* The code is invalid</p>
            <div class="form-group"><select id="mfa-select" name="mfa_type"></select></div>
        </form>
        "#;
        assert_eq!(
            JmsClient::extract_login_error(mfa_page),
            Some("The code is invalid".to_string())
        );

        // v4/v5 登录页 DEMO_MODE 的演示账号提示不能当成错误
        let demo_hint = r#"<p class="red-fonts" style='text-align: center;'>Username: demo Password: demo</p>"#;
        assert_eq!(JmsClient::extract_login_error(demo_hint), None);
    }

    #[test]
    fn build_cookie_header_round_trips_public_key_cookie() {
        let header = JmsClient::build_cookie_header("org", "sid", Some("csrf"), Some("PUBKEY"));
        assert!(header.contains("jms_public_key=PUBKEY"));
        assert!(header.contains("jms_sessionid=sid"));
        assert!(header.contains("jms_csrftoken=csrf"));

        let no_pk = JmsClient::build_cookie_header("org", "sid", None, None);
        assert!(!no_pk.contains("jms_public_key"));
    }

    #[test]
    fn app_entry_location_ignores_login_redirect_query() {
        assert!(JmsClient::is_app_entry_location("/ui/"));
        assert!(JmsClient::is_app_entry_location("/luna/?foo=1"));
        assert!(JmsClient::is_app_entry_location("https://jms.example.com/ui/"));
        assert!(!JmsClient::is_app_entry_location(
            "/core/auth/login/?next=/ui/"
        ));
        assert!(!JmsClient::is_app_entry_location(
            "/core/auth/login/guard/?next=/luna/"
        ));
        assert!(!JmsClient::is_app_entry_location("/core/auth/login/mfa/"));
    }

    fn account(
        id: &str,
        alias: &str,
        name: &str,
        username: &str,
    ) -> crate::models::JmsAssetAccount {
        crate::models::JmsAssetAccount {
            id: id.into(),
            alias: alias.into(),
            name: name.into(),
            username: username.into(),
            privileged: false,
            active: true,
        }
    }

    #[test]
    fn account_token_candidates_follow_version_alias() {
        // v3：alias == 账号名，传入账号 ID 时应改试账号名/用户名
        let v3 = vec![account("u1", "研发高级用户", "研发高级用户", "superdev")];
        assert_eq!(
            JmsClient::account_token_candidates(&v3, "u1"),
            vec!["研发高级用户".to_string(), "superdev".to_string()]
        );

        // v4/v5：alias == 账号 ID，传入 ID 即正确，后续候选仅作兜底
        let v5 = vec![account("u1", "u1", "研发高级用户", "superdev")];
        assert_eq!(
            JmsClient::account_token_candidates(&v5, "u1"),
            vec!["研发高级用户".to_string(), "superdev".to_string()]
        );

        // 列表里找不到该账号时不产生候选
        assert!(JmsClient::account_token_candidates(&v5, "nope").is_empty());
    }
}
