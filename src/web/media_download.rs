use super::*;

use sha2::{Digest, Sha256};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

const DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const DOWNLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const DOWNLOAD_TOTAL_TIMEOUT: Duration = UPLOAD_TOTAL_TIMEOUT;
const DOWNLOAD_MAX_REDIRECTS: usize = 5;
const DOWNLOAD_BUSY_MESSAGE: &str = "另一个镜像上传或下载正在进行，请稍后重试";
const DOWNLOAD_TARGET_DENIED_MESSAGE: &str =
    "下载地址指向本机、链路本地、组播或广播地址，已拒绝；局域网地址不受影响";

/// Which download targets are refused. Loopback, link-local (including the
/// 169.254.169.254 metadata address), unspecified, multicast and broadcast
/// addresses are always denied; private LAN and unique-local ranges stay
/// allowed because images are commonly fetched from a NAS. Production builds
/// have no switch at all; the only relaxation exists in test builds so local
/// test servers bound to 127.0.0.1 stay reachable.
#[derive(Debug, Clone, Copy, Default)]
struct TargetPolicy {
    #[cfg(test)]
    allow_test_loopback: bool,
}

impl TargetPolicy {
    fn allows(self, ip: IpAddr) -> bool {
        #[cfg(test)]
        if self.allow_test_loopback && ip == IpAddr::V4(Ipv4Addr::LOCALHOST) {
            return true;
        }
        !is_denied_download_ip(ip)
    }

    /// Checks a URL whose host is an IP literal. Such hosts never reach the
    /// resolver, so they must be checked here; domain names are left to
    /// `FilteringResolver`, which checks every address it hands out.
    fn allows_url(self, url: &reqwest::Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let literal = host
            .strip_prefix('[')
            .and_then(|host| host.strip_suffix(']'))
            .unwrap_or(host);
        match literal.parse::<IpAddr>() {
            Ok(ip) => self.allows(ip),
            Err(_) => true,
        }
    }
}

fn is_denied_download_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_denied_download_ipv4(ip),
        IpAddr::V6(ip) => match ip.to_ipv4_mapped() {
            Some(mapped) => is_denied_download_ipv4(mapped),
            None => is_denied_download_ipv6(ip),
        },
    }
}

fn is_denied_download_ipv4(ip: Ipv4Addr) -> bool {
    // 0.0.0.0/8 covers the unspecified address; Linux connects 0.0.0.0 to
    // the local host.
    ip.octets()[0] == 0
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
}

fn is_denied_download_ipv6(ip: Ipv6Addr) -> bool {
    let link_local = (ip.segments()[0] & 0xffc0) == 0xfe80;
    ip.is_unspecified() || ip.is_loopback() || ip.is_multicast() || link_local
}

/// Marker error for a refused target. It is matched by type when mapping
/// request errors, so the user sees a fixed message instead of resolver or
/// connector internals.
#[derive(Debug)]
struct DeniedTarget;

impl std::fmt::Display for DeniedTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(DOWNLOAD_TARGET_DENIED_MESSAGE)
    }
}

impl std::error::Error for DeniedTarget {}

/// System resolver that drops denied addresses before the connector sees
/// them. reqwest connects only to the addresses returned here, so a hostname
/// (including one reached through a redirect) that resolves to a denied
/// address fails at connection level, not just at URL validation.
struct FilteringResolver {
    policy: TargetPolicy,
}

impl reqwest::dns::Resolve for FilteringResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let policy = self.policy;
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let resolved: Vec<SocketAddr> =
                tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            let allowed = filter_resolved(resolved, policy)?;
            Ok(Box::new(allowed.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

fn filter_resolved(
    resolved: Vec<SocketAddr>,
    policy: TargetPolicy,
) -> Result<Vec<SocketAddr>, Box<dyn std::error::Error + Send + Sync>> {
    if resolved.is_empty() {
        return Err(Box::new(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no addresses",
        )));
    }
    let allowed: Vec<SocketAddr> = resolved
        .into_iter()
        .filter(|address| policy.allows(address.ip()))
        .collect();
    if allowed.is_empty() {
        return Err(Box::new(DeniedTarget));
    }
    Ok(allowed)
}

#[derive(Deserialize)]
pub(super) struct DownloadMediaRequest {
    pub(super) url: String,
    #[serde(default)]
    pub(super) sha256: Option<String>,
    #[serde(default)]
    pub(super) name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum DownloadState {
    Running,
    Cancelling,
    TimingOut,
    Completing,
    Done,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct DownloadStatus {
    pub(super) id: String,
    pub(super) state: DownloadState,
    pub(super) received: u64,
    pub(super) total: Option<u64>,
    pub(super) error: Option<String>,
    pub(super) name: String,
    /// HTTP status that describes a failure once the background job finishes.
    /// The start request itself always returns 202, so this lets the UI keep
    /// showing the same error semantics as a synchronous endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) code: Option<u16>,
}

struct DownloadJob {
    status: Mutex<DownloadStatus>,
    cancel: Arc<Cancellation>,
}

#[derive(Default)]
struct Cancellation {
    flag: AtomicBool,
    notify: Notify,
}

impl Cancellation {
    fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    async fn cancelled(&self) {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            // Register before checking the flag so notify_waiters cannot race
            // between the check and the wait (there may be multiple observers).
            notified.as_mut().enable();
            if self.flag.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }
}

pub(super) struct MediaDownloadManager {
    current: Mutex<Option<Arc<DownloadJob>>>,
    client: reqwest::Client,
    policy: TargetPolicy,
}

impl MediaDownloadManager {
    pub(super) fn new() -> anyhow::Result<Self> {
        Self::with_policy(TargetPolicy::default())
    }

    /// Test-only constructor that additionally allows exactly 127.0.0.1, so
    /// tests can reach local servers. Every other denied address (including
    /// `::1` and `::ffff:127.0.0.1`) is still refused.
    #[cfg(test)]
    fn new_allowing_test_loopback() -> anyhow::Result<Self> {
        Self::with_policy(TargetPolicy {
            allow_test_loopback: true,
        })
    }

    fn with_policy(policy: TargetPolicy) -> anyhow::Result<Self> {
        let client = reqwest::Client::builder()
            // A proxy can resolve the target itself, bypassing FilteringResolver.
            .no_proxy()
            .connect_timeout(DOWNLOAD_CONNECT_TIMEOUT)
            .timeout(DOWNLOAD_TOTAL_TIMEOUT)
            .dns_resolver(Arc::new(FilteringResolver { policy }))
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if !matches!(attempt.url().scheme(), "http" | "https") {
                    return attempt.error("redirect target is not http or https");
                }
                if attempt.previous().len() > DOWNLOAD_MAX_REDIRECTS {
                    return attempt.error("too many redirects");
                }
                if !policy.allows_url(attempt.url()) {
                    return attempt.error(DeniedTarget);
                }
                attempt.follow()
            }))
            .build()?;
        Ok(Self {
            current: Mutex::new(None),
            client,
            policy,
        })
    }

    pub(super) async fn start(
        self: &Arc<Self>,
        upload_slot: Arc<AsyncMutex<()>>,
        config_store: Arc<RwLock<Config>>,
        request: DownloadMediaRequest,
    ) -> Result<DownloadStatus, ApiError> {
        let url = reqwest::Url::parse(request.url.trim())
            .map_err(|_| ApiError::bad_request("下载 URL 不是有效的绝对地址"))?;
        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "只支持 http 或 https 下载地址",
            ));
        }
        if !self.policy.allows_url(&url) {
            return Err(denied_target_error());
        }
        let expected_sha256 = request.sha256.as_deref().map(parse_sha256).transpose()?;
        let name = match request.name {
            Some(name) => name,
            None => url
                .path_segments()
                .and_then(|segments| segments.filter(|part| !part.is_empty()).next_back())
                .map(str::to_owned)
                .ok_or_else(|| ApiError::bad_request("无法从下载地址推断文件名，请指定 name"))?,
        };
        let name = sanitize_upload_name(&name).map_err(map_media_error)?;

        let upload_guard = upload_slot
            .try_lock_owned()
            .map_err(|_| ApiError::new(StatusCode::CONFLICT, DOWNLOAD_BUSY_MESSAGE))?;
        let config = config_store.read().await.media.clone();
        if !config.enabled {
            return Err(ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "虚拟介质尚未配置",
            ));
        }
        let image_dir = config
            .image_directory
            .ok_or_else(|| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "镜像目录尚未配置"))?;

        let id = generate_token().map_err(ApiError::internal)?;
        let status = DownloadStatus {
            id: id.clone(),
            state: DownloadState::Running,
            received: 0,
            total: None,
            error: None,
            name: name.clone(),
            code: None,
        };
        let job = Arc::new(DownloadJob {
            status: Mutex::new(status.clone()),
            cancel: Arc::new(Cancellation::default()),
        });
        *self
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(job.clone());

        let manager = self.clone();
        let max_upload_bytes = config.max_upload_bytes;
        tokio::spawn(async move {
            let _upload_guard = upload_guard;
            manager
                .run(job, url, name, expected_sha256, image_dir, max_upload_bytes)
                .await;
        });
        Ok(status)
    }

    pub(super) fn status(&self, id: Option<&str>) -> Result<DownloadStatus, ApiError> {
        let current = self
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let job = current
            .as_ref()
            .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "当前没有下载任务"))?;
        let status = job
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if id.is_some_and(|id| id != status.id) {
            return Err(ApiError::new(StatusCode::NOT_FOUND, "下载任务不存在"));
        }
        Ok(status)
    }

    pub(super) fn cancel(&self, id: Option<&str>) -> Result<DownloadStatus, ApiError> {
        let current = self
            .current
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let job = current
            .as_ref()
            .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "当前没有下载任务"))?;
        let mut status = job
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if id.is_some_and(|id| id != status.id) {
            return Err(ApiError::new(StatusCode::NOT_FOUND, "下载任务不存在"));
        }
        if status.state == DownloadState::Cancelling {
            return Ok(status.clone());
        }
        if status.state != DownloadState::Running {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "下载任务正在结束或已经结束",
            ));
        }
        status.state = DownloadState::Cancelling;
        job.cancel.cancel();
        Ok(status.clone())
    }

    async fn run(
        &self,
        job: Arc<DownloadJob>,
        url: reqwest::Url,
        name: String,
        expected_sha256: Option<String>,
        image_dir: PathBuf,
        max_upload_bytes: u64,
    ) {
        let deadline = Instant::now() + DOWNLOAD_TOTAL_TIMEOUT;
        let cancel = job.cancel.as_ref();
        let result = supervise_download(
            &job,
            self.transfer(
                &url,
                &name,
                expected_sha256.as_deref(),
                &image_dir,
                max_upload_bytes,
                &job,
                cancel,
                deadline,
            ),
            deadline,
        )
        .await;
        let mut status = job
            .status
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match result {
            Ok(size) => {
                status.state = DownloadState::Done;
                status.received = size;
                status.total = Some(size);
                status.error = None;
                status.code = None;
            }
            Err(DownloadFailure::Cancelled) => {
                status.state = DownloadState::Cancelled;
                status.error = None;
                status.code = None;
            }
            Err(DownloadFailure::Api(error)) => {
                status.state = DownloadState::Failed;
                status.error = Some(error.message);
                status.code = Some(error.status.as_u16());
            }
        }
    }

    async fn transfer(
        &self,
        url: &reqwest::Url,
        name: &str,
        expected_sha256: Option<&str>,
        image_dir: &Path,
        max_upload_bytes: u64,
        job: &Arc<DownloadJob>,
        cancel: &Cancellation,
        total_deadline: Instant,
    ) -> Result<u64, DownloadFailure> {
        fs::create_dir_all(image_dir)
            .await
            .map_err(|error| DownloadFailure::Api(ApiError::internal(error)))?;
        let final_path = image_dir.join(name);
        let exists = fs::try_exists(&final_path)
            .await
            .map_err(|error| DownloadFailure::Api(ApiError::internal(error)))?;
        if exists {
            return Err(DownloadFailure::Api(ApiError::new(
                StatusCode::CONFLICT,
                "同名镜像已经存在",
            )));
        }
        let mut response = {
            let request = self
                .client
                .get(url.clone())
                .header(reqwest::header::USER_AGENT, "WingmanKVM");
            let remaining = total_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(DownloadFailure::Api(total_timeout_error()));
            }
            let wait = DOWNLOAD_IDLE_TIMEOUT.min(remaining);
            tokio::select! {
                _ = cancel.cancelled() => return Err(DownloadFailure::Cancelled),
                result = tokio::time::timeout(wait, request.send()) => match result {
                    Ok(Ok(response)) => response,
                    Ok(Err(error)) => return Err(DownloadFailure::Api(request_error(error))),
                    Err(_) if remaining <= DOWNLOAD_IDLE_TIMEOUT => {
                        return Err(DownloadFailure::Api(total_timeout_error()));
                    }
                    Err(_) => return Err(DownloadFailure::Api(idle_timeout_error())),
                },
            }
        };
        if !response.status().is_success() {
            return Err(DownloadFailure::Api(ApiError::new(
                StatusCode::BAD_GATEWAY,
                format!("远端返回 HTTP {}", response.status().as_u16()),
            )));
        }
        let total = response.content_length();
        if total.is_some_and(|length| length > max_upload_bytes) {
            return Err(DownloadFailure::Api(too_large_error()));
        }
        update_progress(job, 0, total);
        let directory = image_dir.to_owned();
        let mut partial = tokio::task::spawn_blocking(move || PartialUpload::create(&directory))
            .await
            .map_err(download_worker_error)?
            .map_err(DownloadFailure::Api)?;
        let received_result = async {
            let mut hasher = Sha256::new();
            let mut received = 0_u64;
            loop {
                let remaining = total_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(DownloadFailure::Api(total_timeout_error()));
                }
                let wait = DOWNLOAD_IDLE_TIMEOUT.min(remaining);
                let next = tokio::select! {
                    _ = cancel.cancelled() => return Err(DownloadFailure::Cancelled),
                    result = tokio::time::timeout(wait, response.chunk()) => match result {
                        Ok(result) => result,
                        Err(_) if remaining <= DOWNLOAD_IDLE_TIMEOUT => {
                            return Err(DownloadFailure::Api(total_timeout_error()));
                        }
                        Err(_) => return Err(DownloadFailure::Api(idle_timeout_error())),
                    },
                };
                let chunk = next.map_err(|error| DownloadFailure::Api(request_error(error)))?;
                let Some(chunk) = chunk else { break };
                if chunk.is_empty() {
                    continue;
                }
                let next_size = received.saturating_add(chunk.len() as u64);
                if next_size > max_upload_bytes {
                    return Err(DownloadFailure::Api(too_large_error()));
                }
                received = next_size;
                hasher.update(&chunk);
                partial
                    .file_mut()
                    .write_all(&chunk)
                    .await
                    .map_err(|error| DownloadFailure::Api(ApiError::internal(error)))?;
                update_progress(job, received, total);
            }
            if cancel.flag.load(Ordering::SeqCst) {
                return Err(DownloadFailure::Cancelled);
            }
            if let Some(expected) = expected_sha256 {
                let actual = format!("{:x}", hasher.finalize());
                if actual != expected {
                    return Err(DownloadFailure::Api(ApiError::new(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "SHA256 校验失败，已删除下载的镜像",
                    )));
                }
            }
            partial
                .file_mut()
                .sync_all()
                .await
                .map_err(|error| DownloadFailure::Api(ApiError::internal(error)))?;
            if cancel.flag.load(Ordering::SeqCst) {
                return Err(DownloadFailure::Cancelled);
            }
            Ok::<u64, DownloadFailure>(received)
        }
        .await;
        let received = match received_result {
            Ok(received) => received,
            Err(error) => {
                // File::write_all can accept a buffered write before its
                // blocking syscall finishes. Drain it even on cancellation.
                let _ = partial.file_mut().flush().await;
                // Cleanup can also block on storage. Retain the transfer slot
                // and keep the supervisor responsive until it really finishes.
                tokio::task::spawn_blocking(move || drop(partial))
                    .await
                    .map_err(download_worker_error)?;
                return Err(error);
            }
        };
        let job = job.clone();
        tokio::task::spawn_blocking(move || {
            begin_publication(&job, total_deadline)?;
            match partial.publish(&final_path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(DownloadFailure::Api(ApiError::new(
                        StatusCode::CONFLICT,
                        "同名镜像已经存在",
                    )));
                }
                Err(error) => return Err(DownloadFailure::Api(ApiError::internal(error))),
            }
            Ok(received)
        })
        .await
        .map_err(download_worker_error)?
    }
}

fn download_worker_error(error: tokio::task::JoinError) -> DownloadFailure {
    DownloadFailure::Api(ApiError::internal(error))
}

/// Cancellation and publication have one decision point. Once the synced file
/// is committing its final name, cancelling it could remove an image already
/// observed by another request. Keep that brief phase owned and non-cancellable.
fn begin_publication(job: &DownloadJob, deadline: Instant) -> Result<(), DownloadFailure> {
    let mut status = job
        .status
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if job.cancel.flag.load(Ordering::SeqCst) {
        return Err(DownloadFailure::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(DownloadFailure::Api(total_timeout_error()));
    }
    status.state = DownloadState::Completing;
    Ok(())
}

/// Report interruption immediately, but do not drop a future that owns pending
/// filesystem calls. It must drain and clean up before its transfer slot opens.
async fn supervise_download(
    job: &DownloadJob,
    work: impl Future<Output = Result<u64, DownloadFailure>>,
    deadline: Instant,
) -> Result<u64, DownloadFailure> {
    tokio::pin!(work);
    tokio::select! {
        biased;
        _ = job.cancel.cancelled() => {
            let _ = work.await;
            Err(DownloadFailure::Cancelled)
        }
        _ = tokio::time::sleep_until(deadline.into()) => {
            let stopping = {
                let mut status = job.status.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                if status.state == DownloadState::Completing {
                    false
                } else {
                    let error = total_timeout_error();
                    status.state = DownloadState::TimingOut;
                    status.code = Some(error.status.as_u16());
                    status.error = Some(error.message);
                    job.cancel.cancel();
                    true
                }
            };
            let result = work.await;
            if stopping { Err(DownloadFailure::Api(total_timeout_error())) } else { result }
        }
        result = &mut work => result,
    }
}

#[derive(Debug)]
enum DownloadFailure {
    Cancelled,
    Api(ApiError),
}

fn update_progress(job: &Arc<DownloadJob>, received: u64, total: Option<u64>) {
    let mut status = job
        .status
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if status.state == DownloadState::Running {
        status.received = received;
        status.total = total.or(status.total);
    }
}

fn parse_sha256(value: &str) -> Result<String, ApiError> {
    let value = value.trim();
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ApiError::bad_request("SHA256 必须是 64 位十六进制字符串"));
    }
    Ok(value.to_ascii_lowercase())
}

fn denied_target_error() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        DOWNLOAD_TARGET_DENIED_MESSAGE,
    )
}

fn is_denied_target(error: &reqwest::Error) -> bool {
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = current {
        if error.is::<DeniedTarget>() {
            return true;
        }
        current = error.source();
    }
    false
}

fn request_error(error: reqwest::Error) -> ApiError {
    if is_denied_target(&error) {
        denied_target_error()
    } else if error.is_timeout() {
        ApiError::new(StatusCode::GATEWAY_TIMEOUT, "下载连接超时")
    } else if error.is_redirect() {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "下载重定向过多或目标不是 http/https",
        )
    } else {
        // Signed download URLs and HTTP userinfo can carry credentials. The
        // status is retained and displayed after the transfer, so preserve the
        // error category without copying the URL into that public diagnostic.
        ApiError::new(StatusCode::BAD_GATEWAY, format!("下载请求失败：{}", error.without_url()))
    }
}

fn idle_timeout_error() -> ApiError {
    ApiError::new(
        StatusCode::REQUEST_TIMEOUT,
        "下载空闲超过 30 秒，已中止；请检查网络后重试",
    )
}

fn total_timeout_error() -> ApiError {
    ApiError::new(StatusCode::REQUEST_TIMEOUT, "下载超过 2 小时总时限，已中止")
}

fn too_large_error() -> ApiError {
    ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "镜像超过配置的大小上限")
}

pub(super) async fn download_media(
    State(state): State<AppState>,
    ApiJson(request): ApiJson<DownloadMediaRequest>,
) -> Result<impl IntoResponse, ApiError> {
    let status = state
        .media_download
        .start(state.media_upload.clone(), state.config.clone(), request)
        .await?;
    Ok((StatusCode::ACCEPTED, no_store(Json(status))))
}

pub(super) async fn download_media_status(
    State(state): State<AppState>,
) -> Result<impl IntoResponse, ApiError> {
    Ok(no_store(Json(state.media_download.status(None)?)))
}

pub(super) async fn download_media_status_by_id(
    State(state): State<AppState>,
    ApiPath(id): ApiPath<String>,
) -> Result<impl IntoResponse, ApiError> {
    Ok(no_store(Json(state.media_download.status(Some(&id))?)))
}

#[derive(Deserialize)]
pub(super) struct CancelMediaDownloadRequest {
    id: String,
}

pub(super) async fn cancel_media_download(
    State(state): State<AppState>,
    ApiJson(request): ApiJson<CancelMediaDownloadRequest>,
) -> Result<impl IntoResponse, ApiError> {
    Ok(no_store(Json(
        state.media_download.cancel(Some(&request.id))?,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_ID: AtomicU64 = AtomicU64::new(0);

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let id = TEST_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "wingmankvm-download-test-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn test_config(dir: &Path, max: u64) -> Config {
        let mut config = Config::default();
        config.media.enabled = true;
        config.media.image_directory = Some(dir.to_path_buf());
        config.media.max_upload_bytes = max;
        config
    }

    struct TestServer {
        address: SocketAddr,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn spawn_server() -> TestServer {
        let app = Router::new()
            .route("/file.iso", get(file))
            .route("/large.iso", get(large))
            .route("/chunked.iso", get(chunked))
            .route("/slow.iso", get(slow))
            .route("/to-v6-loopback.iso", get(to_v6_loopback))
            .route("/to-mapped-loopback.iso", get(to_mapped_loopback))
            .route("/to-other-loopback.iso", get(to_other_loopback))
            .route("/to-allowed.iso", get(to_allowed));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        TestServer { address, task }
    }

    async fn file() -> &'static [u8] {
        b"wingman image contents"
    }

    async fn large() -> Vec<u8> {
        vec![7_u8; 128]
    }

    async fn chunked() -> Response {
        let stream = async_stream::stream! {
            for _ in 0..8 {
                yield Ok::<_, std::io::Error>(Bytes::from_static(&[9_u8; 8]));
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        (
            [(CONTENT_TYPE, "application/octet-stream")],
            Body::from_stream(stream),
        )
            .into_response()
    }

    async fn slow() -> Response {
        let stream = async_stream::stream! {
            for _ in 0..200 {
                yield Ok::<_, std::io::Error>(Bytes::from_static(&[3_u8; 4096]));
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        };
        (
            [(CONTENT_TYPE, "application/octet-stream")],
            Body::from_stream(stream),
        )
            .into_response()
    }

    fn redirect_to(location: String) -> Response {
        (StatusCode::FOUND, [(LOCATION, location)]).into_response()
    }

    // Denied redirect targets use the discard port: if the redirect check
    // ever regressed, the follow-up request would hit a closed local port and
    // fail with a different error instead of contacting anything real.
    async fn to_v6_loopback() -> Response {
        redirect_to("http://[::1]:9/file.iso".to_string())
    }

    async fn to_mapped_loopback() -> Response {
        redirect_to("http://[::ffff:127.0.0.1]:9/file.iso".to_string())
    }

    async fn to_other_loopback() -> Response {
        redirect_to("http://127.0.0.2:9/file.iso".to_string())
    }

    async fn to_allowed(headers: HeaderMap) -> Response {
        let host = headers.get(HOST).unwrap().to_str().unwrap().to_owned();
        redirect_to(format!("http://{host}/file.iso"))
    }

    struct Harness {
        dir: TestDir,
        manager: Arc<MediaDownloadManager>,
        slot: Arc<AsyncMutex<()>>,
        config: Arc<RwLock<Config>>,
    }

    impl Harness {
        fn new(max: u64) -> Self {
            Self::with_manager(
                max,
                MediaDownloadManager::new_allowing_test_loopback().unwrap(),
            )
        }

        /// Uses the production constructor, which has no loopback allowance.
        fn production(max: u64) -> Self {
            Self::with_manager(max, MediaDownloadManager::new().unwrap())
        }

        fn with_manager(max: u64, manager: MediaDownloadManager) -> Self {
            let dir = TestDir::new();
            let config = test_config(dir.path(), max);
            Self {
                dir,
                manager: Arc::new(manager),
                slot: Arc::new(AsyncMutex::new(())),
                config: Arc::new(RwLock::new(config)),
            }
        }

        async fn start(
            &self,
            url: String,
            sha256: Option<String>,
            name: Option<String>,
        ) -> Result<DownloadStatus, ApiError> {
            self.manager
                .start(
                    self.slot.clone(),
                    self.config.clone(),
                    DownloadMediaRequest { url, sha256, name },
                )
                .await
        }

        async fn wait_for(&self, id: &str, wanted: &[DownloadState]) -> DownloadStatus {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let status = self.manager.status(Some(id)).unwrap();
                if wanted.contains(&status.state) {
                    return status;
                }
                assert!(
                    Instant::now() < deadline,
                    "download stayed in {:?} (received {})",
                    status.state,
                    status.received
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        fn partials(&self) -> Vec<PathBuf> {
            std::fs::read_dir(self.dir.path())
                .unwrap()
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| {
                    path.extension()
                        .is_some_and(|extension| extension == "partial")
                })
                .collect()
        }
    }

    fn sha256(contents: &[u8]) -> String {
        use sha2::Digest as _;
        format!("{:x}", Sha256::digest(contents))
    }

    #[tokio::test]
    async fn failed_download_status_does_not_retain_signed_url_credentials() {
        // Accept the request, then close before any response headers arrive.
        // This produces a real reqwest transport error containing its URL.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0_u8; 4096];
            tokio::io::AsyncReadExt::read(&mut socket, &mut request).await.unwrap();
        });
        let harness = Harness::new(1024);
        let job = harness.start(
            format!("http://download-user:private-password@{address}/private-image.iso?signature=private-token"),
            None, Some("disk.iso".into()),
        ).await.unwrap();
        let failed = harness.wait_for(&job.id, &[DownloadState::Failed]).await;
        peer.await.unwrap();
        assert_eq!(failed.code, Some(StatusCode::BAD_GATEWAY.as_u16()));
        let text = serde_json::to_string(&failed).unwrap();
        for secret in ["download-user", "private-password", "private-image", "signature", "private-token"] {
            assert!(!text.contains(secret), "download status retained a URL component");
        }
        assert!(!harness.dir.path().join("disk.iso").exists());
        assert!(harness.partials().is_empty());
    }

    #[tokio::test]
    async fn download_http_errors_and_timeouts_do_not_echo_url_credentials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/denied.iso", get(|| async { StatusCode::UNAUTHORIZED }))
            .route("/slow.iso", get(|| async {
                tokio::time::sleep(Duration::from_secs(10)).await;
                StatusCode::OK
            }));
        let task = tokio::spawn(async move { let _ = axum::serve(listener, app).await; });
        let _server = TestServer { address, task };
        let harness = Harness::new(1024);
        let job = harness.start(
            format!("http://download-user:private-password@{address}/denied.iso?signature=private-token"),
            None, Some("disk.iso".into()),
        ).await.unwrap();
        let failed = harness.wait_for(&job.id, &[DownloadState::Failed]).await;
        assert_eq!(failed.code, Some(StatusCode::BAD_GATEWAY.as_u16()));
        assert_eq!(failed.error.as_deref(), Some("远端返回 HTTP 401"));

        let error = reqwest::Client::builder().no_proxy().build().unwrap()
            .get(format!("http://download-user:private-password@{address}/slow.iso?signature=private-token"))
            .timeout(Duration::from_millis(100)).send().await.unwrap_err();
        assert!(error.is_timeout());
        let error = request_error(error);
        assert_eq!(error.status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(error.message, "下载连接超时");
    }

    fn install_storage_job(harness: &Harness) -> Arc<DownloadJob> {
        let job = Arc::new(DownloadJob {
            status: Mutex::new(DownloadStatus {
                id: "storage-job".into(),
                state: DownloadState::Running,
                received: 1,
                total: Some(1),
                error: None,
                name: "storage.img".into(),
                code: None,
            }),
            cancel: Arc::new(Cancellation::default()),
        });
        *harness.manager.current.lock().unwrap() = Some(job.clone());
        job
    }

    async fn assert_storage_interruption(timed_out: bool) {
        let harness = Harness::new(1024);
        let job = install_storage_job(&harness);
        let slot = harness.slot.clone().lock_owned().await;
        let mut partial = PartialUpload::create(harness.dir.path()).unwrap();
        partial.file_mut().write_all(b"x").await.unwrap();
        partial.file_mut().sync_all().await.unwrap();
        let final_path = harness.dir.path().join("storage.img");
        let target = final_path.clone();
        let deadline = Instant::now() + Duration::from_millis(if timed_out { 40 } else { 5000 });
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, blocked) = tokio::sync::oneshot::channel();
        let running = tokio::spawn({
            let job = job.clone();
            async move {
                let _slot = slot;
                let worker_job = job.clone();
                let work = async move {
                    started.send(()).unwrap();
                    blocked.await.unwrap();
                    tokio::task::spawn_blocking(move || {
                        begin_publication(&worker_job, deadline)?;
                        partial
                            .publish(&target)
                            .map_err(|e| DownloadFailure::Api(ApiError::internal(e)))?;
                        Ok(1)
                    })
                    .await
                    .map_err(download_worker_error)?
                };
                supervise_download(&job, work, deadline).await
            }
        });
        ready.await.unwrap();
        let expected = if timed_out {
            DownloadState::TimingOut
        } else {
            assert_eq!(
                harness.manager.cancel(Some("storage-job")).unwrap().state,
                DownloadState::Cancelling
            );
            DownloadState::Cancelling
        };
        let status = harness.wait_for("storage-job", &[expected]).await;
        if timed_out {
            assert_eq!(status.code, Some(408));
        }
        assert!(!running.is_finished());
        assert!(harness.slot.clone().try_lock_owned().is_err());
        assert!(!final_path.exists());
        release.send(()).unwrap();
        let result = running.await.unwrap();
        if timed_out {
            assert!(
                matches!(result, Err(DownloadFailure::Api(error)) if error.status == StatusCode::REQUEST_TIMEOUT)
            );
        } else {
            assert!(matches!(result, Err(DownloadFailure::Cancelled)));
        }
        assert!(!final_path.exists());
        assert!(harness.partials().is_empty());
        assert!(harness.slot.clone().try_lock_owned().is_ok());
    }

    #[tokio::test]
    async fn cancellation_observes_pending_storage_without_releasing_its_slot() {
        assert_storage_interruption(false).await;
    }

    #[tokio::test]
    async fn total_deadline_observes_pending_storage_and_prevents_publication() {
        assert_storage_interruption(true).await;
    }

    #[tokio::test]
    async fn publication_admission_is_atomic_with_cancellation() {
        let harness = Harness::new(1024);
        let job = install_storage_job(&harness);
        let expired = Instant::now() - Duration::from_secs(1);
        assert!(
            matches!(begin_publication(&job, expired), Err(DownloadFailure::Api(error)) if error.status == StatusCode::REQUEST_TIMEOUT)
        );
        assert_eq!(
            harness.manager.status(None).unwrap().state,
            DownloadState::Running
        );
        let deadline = Instant::now() + Duration::from_millis(30);
        begin_publication(&job, deadline).unwrap();
        assert_eq!(
            harness
                .manager
                .cancel(Some("storage-job"))
                .unwrap_err()
                .status,
            StatusCode::CONFLICT
        );
        let result = supervise_download(
            &job,
            async {
                tokio::time::sleep(Duration::from_millis(60)).await;
                Ok(1)
            },
            deadline,
        )
        .await
        .unwrap();
        assert_eq!(result, 1);
        assert!(!job.cancel.flag.load(Ordering::SeqCst));
        assert_eq!(
            harness.manager.status(None).unwrap().state,
            DownloadState::Completing
        );
    }

    #[tokio::test]
    async fn downloads_and_publishes_with_matching_sha256() {
        let server = spawn_server().await;
        let harness = Harness::new(1024);
        let url = format!("http://{}/file.iso", server.address);
        let status = harness
            .start(url, Some(sha256(b"wingman image contents")), None)
            .await
            .unwrap();
        assert_eq!(status.state, DownloadState::Running);
        assert_eq!(status.name, "file.iso");
        let finished = harness
            .wait_for(&status.id, &[DownloadState::Done, DownloadState::Failed])
            .await;
        assert_eq!(finished.state, DownloadState::Done, "{:?}", finished.error);
        assert_eq!(finished.received, 22);
        assert_eq!(finished.total, Some(22));
        assert_eq!(
            std::fs::read(harness.dir.path().join("file.iso")).unwrap(),
            b"wingman image contents"
        );
        assert!(harness.partials().is_empty());
        assert!(harness.slot.try_lock().is_ok());
    }

    #[tokio::test]
    async fn sha256_mismatch_removes_the_partial_file() {
        let server = spawn_server().await;
        let harness = Harness::new(1024);
        let url = format!("http://{}/file.iso", server.address);
        let status = harness
            .start(url, Some("0".repeat(64)), None)
            .await
            .unwrap();
        let finished = harness
            .wait_for(&status.id, &[DownloadState::Done, DownloadState::Failed])
            .await;
        assert_eq!(finished.state, DownloadState::Failed);
        assert_eq!(finished.code, Some(422));
        assert!(finished.error.unwrap().contains("SHA256"));
        assert!(!harness.dir.path().join("file.iso").exists());
        assert!(harness.partials().is_empty());
    }

    #[tokio::test]
    async fn existing_image_is_not_replaced() {
        let server = spawn_server().await;
        let harness = Harness::new(1024);
        let destination = harness.dir.path().join("file.iso");
        std::fs::write(&destination, b"existing image").unwrap();
        let status = harness
            .start(format!("http://{}/file.iso", server.address), None, None)
            .await
            .unwrap();
        let finished = harness
            .wait_for(&status.id, &[DownloadState::Done, DownloadState::Failed])
            .await;
        assert_eq!(finished.state, DownloadState::Failed);
        assert_eq!(finished.code, Some(409));
        assert_eq!(std::fs::read(&destination).unwrap(), b"existing image");
        assert!(harness.partials().is_empty());
    }

    #[tokio::test]
    async fn size_limit_prechecks_content_length_and_streamed_bytes() {
        let server = spawn_server().await;
        let harness = Harness::new(16);
        let url = format!("http://{}/large.iso", server.address);
        let status = harness.start(url, None, None).await.unwrap();
        let finished = harness
            .wait_for(&status.id, &[DownloadState::Done, DownloadState::Failed])
            .await;
        assert_eq!(finished.state, DownloadState::Failed);
        assert_eq!(finished.code, Some(413));
        assert!(!harness.dir.path().join("large.iso").exists());
        assert!(harness.partials().is_empty());

        let harness = Harness::new(16);
        let url = format!("http://{}/chunked.iso", server.address);
        let status = harness.start(url, None, None).await.unwrap();
        let finished = harness
            .wait_for(&status.id, &[DownloadState::Done, DownloadState::Failed])
            .await;
        assert_eq!(finished.state, DownloadState::Failed);
        assert_eq!(finished.code, Some(413));
        assert!(!harness.dir.path().join("chunked.iso").exists());
        assert!(harness.partials().is_empty());
    }

    #[tokio::test]
    async fn only_http_and_https_urls_are_accepted() {
        let harness = Harness::new(1024);
        for url in [
            "ftp://127.0.0.1/file.iso".to_string(),
            "file:///etc/passwd".to_string(),
        ] {
            let error = harness.start(url, None, None).await.unwrap_err();
            assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        assert!(harness.manager.status(None).is_err());
    }

    #[tokio::test]
    async fn invalid_names_and_hashes_are_rejected_before_downloading() {
        let harness = Harness::new(1024);
        let error = harness
            .start("http://127.0.0.1/firmware.bin".to_string(), None, None)
            .await
            .unwrap_err();
        assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
        let error = harness
            .start(
                "http://127.0.0.1/image.iso".to_string(),
                None,
                Some("../escape.iso".to_string()),
            )
            .await
            .unwrap_err();
        assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY);
        let error = harness
            .start(
                "http://127.0.0.1/image.iso".to_string(),
                Some("not-a-hash".to_string()),
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(error.status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn cancel_stops_a_running_download_and_cleans_up() {
        let server = spawn_server().await;
        let harness = Harness::new(4 * 1024 * 1024);
        let url = format!("http://{}/slow.iso", server.address);
        let status = harness.start(url, None, None).await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let current = harness.manager.status(Some(&status.id)).unwrap();
            if current.received > 0 {
                break;
            }
            assert!(Instant::now() < deadline, "download produced no data");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        harness.manager.cancel(Some(&status.id)).unwrap();
        let finished = harness
            .wait_for(
                &status.id,
                &[
                    DownloadState::Cancelled,
                    DownloadState::Done,
                    DownloadState::Failed,
                ],
            )
            .await;
        assert_eq!(finished.state, DownloadState::Cancelled);
        assert!(!harness.dir.path().join("slow.iso").exists());
        assert!(harness.partials().is_empty());
    }

    #[tokio::test]
    async fn download_and_upload_share_one_exclusive_slot() {
        let server = spawn_server().await;
        let harness = Harness::new(4 * 1024 * 1024);
        let held = harness.slot.clone().lock_owned().await;
        let error = harness
            .start(format!("http://{}/file.iso", server.address), None, None)
            .await
            .unwrap_err();
        assert_eq!(error.status, StatusCode::CONFLICT);
        drop(held);

        let status = harness
            .start(format!("http://{}/slow.iso", server.address), None, None)
            .await
            .unwrap();
        assert!(harness.slot.clone().try_lock_owned().is_err());
        harness.manager.cancel(Some(&status.id)).unwrap();
        harness
            .wait_for(&status.id, &[DownloadState::Cancelled])
            .await;
        assert!(harness.slot.clone().try_lock_owned().is_ok());
    }

    #[test]
    fn cancel_payload_requires_a_job_id() {
        assert!(serde_json::from_value::<CancelMediaDownloadRequest>(json!({})).is_err());
        assert_eq!(
            serde_json::from_value::<CancelMediaDownloadRequest>(json!({"id":"job"}))
                .unwrap()
                .id,
            "job"
        );
    }

    #[test]
    fn environment_proxy_cannot_bypass_the_download_policy() {
        const CHILD: &str = "WINGMANKVM_TEST_DOWNLOAD_PROXY";
        if std::env::var_os(CHILD).is_none() {
            // Change only a fresh test process's environment, never the other
            // tests' proxy settings. This endpoint is deliberately unavailable.
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let proxy = format!("http://{}", listener.local_addr().unwrap());
            drop(listener);
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child.args(["--exact", "web::media_download::tests::environment_proxy_cannot_bypass_the_download_policy", "--nocapture"])
                .env(CHILD, "1").env_remove("REQUEST_METHOD");
            for key in [
                "HTTP_PROXY",
                "http_proxy",
                "HTTPS_PROXY",
                "https_proxy",
                "ALL_PROXY",
                "all_proxy",
            ] {
                child.env(key, &proxy);
            }
            for key in ["NO_PROXY", "no_proxy"] {
                child.env(key, "");
            }
            assert!(child.status().unwrap().success());
            return;
        }
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let production = Harness::production(1024 * 1024);
            let job = production
                .start("http://localhost/image.iso".into(), None, None)
                .await
                .unwrap();
            let failed = production
                .wait_for(&job.id, &[DownloadState::Failed, DownloadState::Done])
                .await;
            assert_eq!(failed.state, DownloadState::Failed);
            assert_eq!(failed.code, Some(StatusCode::UNPROCESSABLE_ENTITY.as_u16()));
            assert_eq!(
                failed.error.as_deref(),
                Some(DOWNLOAD_TARGET_DENIED_MESSAGE)
            );
            let server = spawn_server().await;
            let direct = Harness::new(1024 * 1024);
            let job = direct
                .start(format!("http://{}/file.iso", server.address), None, None)
                .await
                .unwrap();
            assert_eq!(
                direct
                    .wait_for(&job.id, &[DownloadState::Failed, DownloadState::Done])
                    .await
                    .state,
                DownloadState::Done
            );
        });
    }

    #[tokio::test]
    async fn cancelling_an_old_job_does_not_cancel_its_replacement() {
        let server = spawn_server().await;
        let harness = Harness::new(4 * 1024 * 1024);
        let first = harness
            .start(format!("http://{}/file.iso", server.address), None, None)
            .await
            .unwrap();
        harness.wait_for(&first.id, &[DownloadState::Done]).await;
        let second = harness
            .start(format!("http://{}/slow.iso", server.address), None, None)
            .await
            .unwrap();
        let error = harness.manager.cancel(Some(&first.id)).unwrap_err();
        assert_eq!(error.status, StatusCode::NOT_FOUND);
        assert_eq!(
            harness.manager.status(Some(&second.id)).unwrap().state,
            DownloadState::Running
        );
        harness.manager.cancel(Some(&second.id)).unwrap();
        harness
            .wait_for(&second.id, &[DownloadState::Cancelled])
            .await;
    }

    const DENIED_LITERAL_URLS: &[&str] = &[
        "http://127.0.0.1/image.iso",
        "http://127.8.9.10:8080/image.iso",
        "http://2130706433/image.iso",
        "https://0x7f.1/image.iso",
        "http://0.0.0.0/image.iso",
        "http://0.1.2.3/image.iso",
        "http://169.254.169.254/latest/image.iso",
        "http://224.0.0.1/image.iso",
        "http://239.255.255.250/image.iso",
        "http://255.255.255.255/image.iso",
        "http://[::1]/image.iso",
        "http://[::]/image.iso",
        "http://[fe80::1]/image.iso",
        "http://[febf::1]/image.iso",
        "http://[ff02::1]/image.iso",
        "http://[::ffff:127.0.0.1]/image.iso",
        "http://[::ffff:169.254.169.254]/image.iso",
        "http://[::ffff:0.0.0.0]/image.iso",
    ];

    #[tokio::test]
    async fn production_rejects_denied_ip_literals_before_starting() {
        let harness = Harness::production(1024);
        for url in DENIED_LITERAL_URLS {
            let error = harness
                .start(url.to_string(), None, None)
                .await
                .unwrap_err();
            assert_eq!(error.status, StatusCode::UNPROCESSABLE_ENTITY, "{url}");
            assert_eq!(error.message, DOWNLOAD_TARGET_DENIED_MESSAGE, "{url}");
        }
        assert!(harness.manager.status(None).is_err());
        assert!(harness.slot.try_lock().is_ok());
    }

    #[tokio::test]
    async fn test_loopback_allowance_covers_only_127_0_0_1() {
        let harness = Harness::new(1024);
        for url in DENIED_LITERAL_URLS.iter().filter(|url| {
            // Decimal and hex forms normalize to 127.0.0.1 and are allowed here.
            reqwest::Url::parse(url).unwrap().host_str() != Some("127.0.0.1")
        }) {
            let error = harness
                .start(url.to_string(), None, None)
                .await
                .unwrap_err();
            assert_eq!(error.message, DOWNLOAD_TARGET_DENIED_MESSAGE, "{url}");
        }
    }

    #[tokio::test]
    async fn redirect_to_a_denied_literal_fails_without_publishing() {
        let server = spawn_server().await;
        for path in [
            "to-v6-loopback.iso",
            "to-mapped-loopback.iso",
            "to-other-loopback.iso",
        ] {
            let harness = Harness::new(1024);
            let url = format!("http://{}/{path}", server.address);
            let status = harness.start(url, None, None).await.unwrap();
            let finished = harness
                .wait_for(&status.id, &[DownloadState::Done, DownloadState::Failed])
                .await;
            assert_eq!(finished.state, DownloadState::Failed, "{path}");
            assert_eq!(finished.code, Some(422), "{path}");
            assert_eq!(
                finished.error.as_deref(),
                Some(DOWNLOAD_TARGET_DENIED_MESSAGE),
                "{path}"
            );
            assert!(!harness.dir.path().join(path).exists());
            assert!(harness.partials().is_empty());
        }

        // Redirects to an allowed target keep working.
        let harness = Harness::new(1024);
        let url = format!("http://{}/to-allowed.iso", server.address);
        let status = harness.start(url, None, None).await.unwrap();
        let finished = harness
            .wait_for(&status.id, &[DownloadState::Done, DownloadState::Failed])
            .await;
        assert_eq!(finished.state, DownloadState::Done, "{:?}", finished.error);
        assert_eq!(
            std::fs::read(harness.dir.path().join("to-allowed.iso")).unwrap(),
            b"wingman image contents"
        );
    }

    #[tokio::test]
    async fn production_refuses_a_hostname_resolving_to_loopback() {
        // `localhost` passes the URL check (it is not an IP literal) and must
        // be stopped by the resolver, even though a server is listening.
        let server = spawn_server().await;
        let harness = Harness::production(1024);
        let url = format!("http://localhost:{}/file.iso", server.address.port());
        let status = harness.start(url, None, None).await.unwrap();
        let finished = harness
            .wait_for(&status.id, &[DownloadState::Done, DownloadState::Failed])
            .await;
        assert_eq!(finished.state, DownloadState::Failed);
        assert_eq!(finished.code, Some(422));
        assert_eq!(
            finished.error.as_deref(),
            Some(DOWNLOAD_TARGET_DENIED_MESSAGE)
        );
        assert!(!harness.dir.path().join("file.iso").exists());
        assert!(harness.partials().is_empty());
        assert!(harness.slot.try_lock().is_ok());
    }

    #[tokio::test]
    async fn production_resolver_rejects_localhost_directly() {
        use reqwest::dns::Resolve as _;
        let resolver = FilteringResolver {
            policy: TargetPolicy::default(),
        };
        let name: reqwest::dns::Name = "localhost".parse().unwrap();
        let error = match resolver.resolve(name).await {
            Ok(addrs) => panic!("localhost resolved to {:?}", addrs.collect::<Vec<_>>()),
            Err(error) => error,
        };
        assert!(error.is::<DeniedTarget>(), "{error}");
    }

    #[test]
    fn private_lan_and_public_addresses_pass_the_policy() {
        let policy = TargetPolicy::default();
        for ip in [
            "10.0.0.5",
            "172.16.4.2",
            "172.31.255.254",
            "192.168.1.20",
            "100.64.0.1",
            "8.8.8.8",
            "169.253.255.255",
            "169.255.0.1",
            "fd12:3456:789a::1",
            "fc00::1",
            "2001:db8::1",
            "fec0::1",
            "::ffff:192.168.1.20",
        ] {
            assert!(policy.allows(ip.parse().unwrap()), "{ip}");
        }
        for url in [
            "http://192.168.1.20/image.iso",
            "http://[fd00::20]:8080/image.iso",
            "https://nas.local/image.iso",
        ] {
            assert!(
                policy.allows_url(&reqwest::Url::parse(url).unwrap()),
                "{url}"
            );
        }
        for url in DENIED_LITERAL_URLS {
            assert!(
                !policy.allows_url(&reqwest::Url::parse(url).unwrap()),
                "{url}"
            );
        }
    }

    #[test]
    fn resolved_addresses_are_filtered_and_all_denied_is_an_error() {
        let policy = TargetPolicy::default();
        let mixed: Vec<SocketAddr> = vec![
            "127.0.0.1:0".parse().unwrap(),
            "192.168.1.2:0".parse().unwrap(),
            "[::1]:0".parse().unwrap(),
            "[fe80::1]:0".parse().unwrap(),
            "[fd00::2]:0".parse().unwrap(),
        ];
        assert_eq!(
            filter_resolved(mixed, policy).unwrap(),
            vec![
                "192.168.1.2:0".parse::<SocketAddr>().unwrap(),
                "[fd00::2]:0".parse().unwrap(),
            ]
        );
        let denied: Vec<SocketAddr> = vec![
            "127.0.0.1:0".parse().unwrap(),
            "[::ffff:127.0.0.1]:0".parse().unwrap(),
            "169.254.169.254:0".parse().unwrap(),
        ];
        assert!(
            filter_resolved(denied, policy)
                .unwrap_err()
                .is::<DeniedTarget>()
        );
        assert!(
            !filter_resolved(Vec::new(), policy)
                .unwrap_err()
                .is::<DeniedTarget>()
        );
    }
}
