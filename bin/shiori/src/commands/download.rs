// Modified by AlanWanco for shiorico; derived from Apache-2.0 iori/Shiori.
use super::inspect::{InspectorOptions, get_default_external_inspector};
use crate::{
    ShioriApp,
    commands::{DEFAULT_WAIT_INTERVAL_SECONDS, ShioriArgs},
    i18n::ClapI18n,
    inspect::InspectPlaylist,
};
use clap::{Args, Parser};
use clap_handler::handler;
use fake_user_agent::get_chrome_rua;
use iori::{
    IoriHttp,
    cache::{
        IoriCache,
        opendal::{Operator, services},
    },
    context::IoriContext,
    dash::live::CommonDashLiveSource,
    download::{ParallelDownloader, spawn_ctrlc_handler},
    hls::HlsLiveSource,
    merge::IoriMerger,
    raw::{HttpFileSource, RawDataSource, RawRemoteSegmentsSource},
    utils::{detect_manifest_type, sanitize},
};
use reqwest::{
    Client, IntoUrl,
    header::{HeaderMap, HeaderName, HeaderValue, USER_AGENT},
};
use shiori_plugin::{ContentType, InspectorArguments, PlaylistType, ShioriContext};
use std::{
    num::{NonZeroU32, NonZeroU64},
    path::PathBuf,
    str::FromStr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::oneshot;

#[cfg(feature = "ffmpeg")]
type MergerType = iori_ffmpeg::FFmpegMerger;
#[cfg(not(feature = "ffmpeg"))]
type MergerType = iori::merge::MkvmergeMerger;

const DEFAULT_NICO_RELAY_BUFFER_SEGMENTS: usize = 3;

#[derive(Parser, Clone, Default)]
#[clap(name = "download", visible_alias = "dl", short_flag = 'D')]
pub struct DownloadCommand<I>
where
    I: Args + Clone + Default + Send + Sync + 'static,
{
    #[clap(flatten)]
    pub http: HttpOptions,

    #[clap(flatten)]
    pub download: DownloadOptions,

    #[clap(flatten)]
    pub cache: CacheOptions,

    #[clap(flatten)]
    pub output: OutputOptions,

    #[clap(flatten)]
    pub decrypt: DecryptOptions,

    #[clap(skip)]
    pub extra: ExtraOptions,

    #[clap(short, long)]
    #[clap(about_ll = "download-wait")]
    pub wait: bool,

    #[clap(long, default_value = "30")]
    #[clap(about_ll = "download-wait-interval")]
    pub wait_interval: Option<NonZeroU64>,

    /// Hidden option for TUI to keep compatibility with old version.
    #[clap(long, alias = "experimental-ui")]
    #[clap(hide = true)]
    pub tui: bool,

    #[clap(long)]
    #[clap(about_ll = "download-no-tui")]
    pub no_tui: bool,

    #[clap(flatten)]
    pub inspector_options: I,

    #[clap(about_ll = "download-url")]
    pub url: String,
}

impl<Ext> DownloadCommand<Ext>
where
    Ext: Args + Clone + Default + Send + Sync + 'static + shiori_plugin::InspectorArguments,
{
    pub async fn download(self, stop_signal: oneshot::Receiver<()>) -> anyhow::Result<()> {
        let app = ShioriApp::new(self.clone());

        // For eplus, cookies from the inspect phase include both CDN-domain cookies
        // (CloudFront, for stream.live.eplus.jp) and session cookies (for live.eplus.jp).
        // CloudFront entries retain their Set-Cookie Domain/Path attributes, so adding
        // the same list under the event URL does not make them visible to the event page;
        // it only makes the session cookies available to the refresh task.
        let eplus_event_cookies = if self.extra.platform.as_deref() == Some("eplus") {
            self.extra
                .original_url
                .as_ref()
                .map(|event_url| (self.http.cookies.clone(), event_url.clone()))
        } else {
            None
        };

        let http = self.http.into_client(&self.url);

        // Parse the same cookie list against the event URL so reqwest sends session
        // cookies when the refresh task GETs the event page.
        if let Some((cookies, event_url)) = &eplus_event_cookies {
            http.add_cookies(cookies.clone(), event_url);
        }

        let context = IoriContext {
            client: http.client(),
            shaka_packager_command: self.decrypt.shaka_packager_command.clone().into(),
            manifest_retries: self.download.manifest_retries,
            segment_retries: self.download.segment_retries,
            probe_backfill: false,
        };

        let pipe_buffer_segments = if self.extra.platform.as_deref() == Some("niconico") {
            self.inspector_options
                .get_string("nico-relay-buffer-segments")
                .and_then(|value| value.parse::<usize>().ok())
                .unwrap_or(DEFAULT_NICO_RELAY_BUFFER_SEGMENTS)
        } else {
            0
        };

        let playlist_type = match self.extra.playlist_type {
            Some(ty) => ty,
            None => detect_manifest_type(&self.url, &context.client)
                .await
                .map(|is_m3u8| {
                    if is_m3u8 {
                        PlaylistType::HLS
                    } else {
                        PlaylistType::DASH
                    }
                })?,
        };

        // Niconico only serves the sliding-window backfill that the dual cursor
        // relies on to Premium accounts, and chase play already downloads from
        // the start of the program, which makes the second cursor redundant.
        let dual_cursor = if matches!(
            playlist_type,
            PlaylistType::RawData | PlaylistType::Http | PlaylistType::RawRemoteSegments(_)
        ) {
            self.download.dual_cursor
        } else {
            resolve_dual_cursor(
                self.download.dual_cursor,
                self.extra.platform.as_deref(),
                self.extra.premium,
                self.inspector_options.get_boolean("nico-chase-play"),
            )?
        };

        // Probing older segments only makes sense together with the backfill
        // cursor, which is what --dual-cursor turns on.
        let context = IoriContext {
            probe_backfill: dual_cursor,
            ..context
        };

        let downloader = ParallelDownloader::builder(context)
            .app(app)
            .concurrency(self.download.concurrency)
            .retries(self.download.segment_retries)
            .dual_cursor(dual_cursor)
            .cache(self.cache.into_cache()?)
            .merger(
                self.output
                    .into_merger(self.extra.streams_hint, pipe_buffer_segments)?,
            )
            .stop_signal(stop_signal);
        let live_idle_timeout = if self.download.disable_live_idle_timeout {
            None
        } else if let Some(timeout) = self.download.live_idle_timeout {
            Some(Duration::from_secs(timeout))
        } else if self.wait {
            None
        } else {
            Some(Duration::from_secs(30))
        };
        let wait_interval = Duration::from_secs(
            self.wait_interval
                .map(NonZeroU64::get)
                .unwrap_or(DEFAULT_WAIT_INTERVAL_SECONDS),
        );

        match playlist_type {
            PlaylistType::HLS | PlaylistType::Unknown => {
                if matches!(playlist_type, PlaylistType::Unknown) {
                    log::warn!(
                        "Unknown playlist type detected, attempting to download as HLS playlist..."
                    );
                }

                let is_eplus = self.extra.platform.as_deref() == Some("eplus");
                if is_eplus {
                    if let Some(event_url) = self.extra.original_url {
                        let eplus_credentials = match (
                            self.inspector_options.get_string("eplus-username"),
                            self.inspector_options.get_string("eplus-password"),
                        ) {
                            (Some(username), Some(password)) => {
                                Some(iori_eplus::source::EplusCredentials { username, password })
                            }
                            _ => None,
                        };
                        let eplus_refresh_interval = self
                            .inspector_options
                            .get_string("eplus-refresh-interval")
                            .and_then(|value| value.parse::<u64>().ok())
                            .map(Duration::from_secs);

                        // Use EplusSource which wraps HlsLiveSource with cookie refresh.
                        // The IoriHttp `http` has all cookies (session + CloudFront) from
                        // the inspect phase. EplusSource will use it to build its own
                        // IoriContext with the shared cookie store, and spawn a background
                        // task that periodically re-fetches the event page to refresh
                        // CloudFront cookies.
                        let source = iori_eplus::source::EplusSource::new(
                            http,
                            self.url,
                            event_url,
                            self.decrypt.key.as_deref(),
                            eplus_credentials,
                        )?
                        .with_initial_segment_limit(self.download.initial_segments)
                        .with_idle_timeout(live_idle_timeout)
                        .with_manifest_retry_interval(self.wait.then_some(wait_interval))
                        .with_refresh_interval(eplus_refresh_interval);
                        downloader.download(source).await?;
                    } else {
                        log::warn!(
                            "[eplus] No event URL found for cookie refresh, \
                             falling back to standard HLS source."
                        );
                        let source = HlsLiveSource::new(self.url, self.decrypt.key.as_deref())?
                            .with_initial_segment_limit(self.download.initial_segments)
                            .with_idle_timeout(live_idle_timeout);
                        downloader.download(source).await?;
                    }
                } else if self.wait
                    && let Some(original_url) = self.extra.original_url.as_deref()
                    && shiori_plugin_sheeta::is_sheeta_url(original_url)
                {
                    let source = shiori_plugin_sheeta::SheetaSource::new(
                        http.clone(),
                        self.url.clone(),
                        original_url.to_string(),
                        self.decrypt.key.as_deref(),
                        matches!(self.extra.content_type.as_ref(), Some(ContentType::Archive)),
                        true,
                    )
                    .await?
                    .with_initial_segment_limit(self.download.initial_segments)
                    .with_manifest_retry_interval(Some(wait_interval))
                    .with_idle_timeout(live_idle_timeout);
                    downloader.download(source).await?;
                } else {
                    let source = HlsLiveSource::new(self.url, self.decrypt.key.as_deref())?
                        .with_initial_segment_limit(self.download.initial_segments)
                        .with_manifest_retry_interval(self.wait.then_some(wait_interval))
                        .with_idle_timeout(live_idle_timeout);
                    downloader.download(source).await?;
                }
            }
            PlaylistType::DASH => {
                let source = CommonDashLiveSource::new(
                    self.url.parse()?,
                    self.decrypt.key.as_deref(),
                    // self.decrypt.shaka_packager_command.clone(),
                )?;
                downloader.download(source).await?;
            }
            PlaylistType::RawData => {
                if let Some(initial_playlist_data) = self.extra.initial_playlist_data {
                    let source = RawDataSource::new(initial_playlist_data, self.url.clone());
                    downloader.download(source).await?;
                }
            }
            PlaylistType::Http => {
                let source = HttpFileSource::new(self.url, "raw".to_string());
                downloader.download(source).await?;
            }
            PlaylistType::RawRemoteSegments(segments) => {
                let source = RawRemoteSegmentsSource::new(segments);
                downloader.download(source).await?;
            }
        }

        Ok(())
    }

    fn merge(mut self, from: Self) -> Self {
        self.url = from.url;
        self.http.headers.extend(from.http.headers);
        self.http.cookies.extend(from.http.cookies);
        if self.http.proxy.is_none() {
            self.http.proxy = from.http.proxy;
        }
        if self.decrypt.key.is_none() {
            self.decrypt.key = from.decrypt.key;
        }
        if let Some(merge_output) = self.output.merge_output.as_mut() {
            if let Some(title) = from.output.output.as_ref() {
                if merge_output.as_os_str().is_empty() || merge_output == std::path::Path::new(".") {
                    *merge_output = title.clone();
                } else if is_merge_output_dir_hint(merge_output) {
                    *merge_output = merge_output.join(title);
                }
            }
        }
        if self.output.output.is_none() && !self.output.output_mode.pipe {
            self.output.output = from.output.output;
        }
        self.extra = from.extra;

        self
    }
}

/// Decide whether the dual-cursor download mode may run.
///
/// `--dual-cursor` and `--nico-chase-play` both depend on Niconico Premium
/// entitlements, so the entitlement reported during inspect decides between
/// running, ignoring, or rejecting the request.
fn resolve_dual_cursor(
    requested: bool,
    platform: Option<&str>,
    premium: Option<bool>,
    chase_play: bool,
) -> anyhow::Result<bool> {
    if !requested || platform != Some("niconico") {
        return Ok(requested);
    }

    match premium {
        Some(true) if chase_play => {
            log::warn!("--dual-cursor is ignored because --nico-chase-play is enabled.");
            Ok(false)
        }
        Some(true) => Ok(true),
        Some(false) => anyhow::bail!(
            "--dual-cursor is only available to Niconico Premium members; \
             the given user session is not a premium account"
        ),
        None => Ok(requested),
    }
}

#[derive(Args, Clone, Debug)]
pub struct HttpOptions {
    #[clap(short = 'H', long = "header")]
    #[clap(about_ll = "download-http-headers")]
    pub headers: Vec<String>,

    #[clap(long = "cookie")]
    #[clap(about_ll = "download-http-cookies")]
    pub cookies: Vec<String>,

    #[clap(short, long, default_value = "10")]
    #[clap(about_ll = "download-http-timeout")]
    pub timeout: u64,

    #[clap(long, visible_alias = "http1")]
    #[clap(about_ll = "download-http-http1-only")]
    pub http1_only: bool,

    #[clap(long = "proxy")]
    #[clap(about_ll = "download-http-proxy")]
    pub proxy: Option<String>,
}

impl HttpOptions {
    pub fn into_client(self, url: impl IntoUrl) -> IoriHttp {
        let mut headers = HeaderMap::new();

        for header in &self.headers {
            let (key, value) = header.split_once(':').expect("Invalid header");
            headers.insert(
                HeaderName::from_str(key.trim()).expect("Invalid header name"),
                HeaderValue::from_str(value.trim()).expect("Invalid header value"),
            );
        }

        let proxy = self.proxy.clone();
        let client = IoriHttp::new(move || {
            let mut builder = Client::builder()
                .default_headers(headers.clone())
                .connection_verbose(true)
                .timeout(Duration::from_secs(self.timeout))
                .danger_accept_invalid_certs(true);
            if !headers.contains_key(USER_AGENT) {
                builder = builder.user_agent(get_chrome_rua());
            }
            if self.http1_only {
                builder = builder.http1_only().http1_title_case_headers();
            }
            if let Some(proxy) = &proxy {
                builder = builder.proxy(reqwest::Proxy::all(proxy).expect("Invalid proxy"));
            }
            builder
        });
        client.add_cookies(self.cookies, url);
        client
    }
}

impl Default for HttpOptions {
    fn default() -> Self {
        Self {
            headers: Vec::new(),
            cookies: Vec::new(),
            timeout: 10,
            http1_only: false,
            proxy: None,
        }
    }
}

#[derive(Args, Clone, Debug)]
pub struct DownloadOptions {
    #[clap(long, alias = "threads", default_value = "5")]
    #[clap(about_ll = "download-concurrency")]
    pub concurrency: NonZeroU32,

    #[clap(long, default_value = "5")]
    #[clap(about_ll = "download-segment-retries")]
    pub segment_retries: u32,

    #[clap(long, default_value = "3")]
    #[clap(about_ll = "download-manifest-retries")]
    pub manifest_retries: u32,

    #[clap(about_ll = "download-initial-segments")]
    #[clap(long)]
    pub initial_segments: Option<usize>,

    #[clap(about_ll = "download-live-idle-timeout")]
    #[clap(long)]
    pub live_idle_timeout: Option<u64>,

    #[clap(long = "no-live-idle-timeout")]
    pub disable_live_idle_timeout: bool,

    #[clap(long)]
    #[clap(about_ll = "download-dual-cursor")]
    pub dual_cursor: bool,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            concurrency: NonZeroU32::new(5).unwrap(),
            segment_retries: 5,
            manifest_retries: 3,
            initial_segments: None,
            live_idle_timeout: None,
            disable_live_idle_timeout: false,
            dual_cursor: false,
        }
    }
}

#[derive(Args, Clone, Debug, Default)]
pub struct CacheOptions {
    #[clap(short = 'm', long)]
    #[clap(about_ll = "download-cache-in-menory-cache")]
    pub in_memory_cache: bool,

    #[clap(long, env = "TEMP_DIR")]
    #[clap(about_ll = "download-cache-temp-dir")]
    pub temp_dir: Option<PathBuf>,

    #[clap(long)]
    #[clap(about_ll = "download-cache-cache-dir")]
    pub cache_dir: Option<PathBuf>,

    #[clap(long = "experimental-opendal")]
    pub opendal: bool,

    #[clap(long = "experimental-stream-dir-cache")]
    #[clap(about_ll = "download-cache-experimental-stream-dir-cache")]
    pub stream_dir_cache: bool,
}

impl CacheOptions {
    pub fn into_cache(self) -> anyhow::Result<IoriCache> {
        Ok(if self.in_memory_cache {
            IoriCache::memory()
        } else if let Some(cache_dir) = self.cache_dir {
            if self.stream_dir_cache {
                IoriCache::stream_dir_file(cache_dir)?
            } else {
                IoriCache::file(cache_dir)?
            }
        } else {
            let mut cache_dir = self
                .temp_dir
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(std::env::temp_dir);

            let started_at = SystemTime::now();
            let started_at = started_at.duration_since(UNIX_EPOCH).unwrap().as_millis();
            cache_dir.push(format!("shiorico_{started_at}_{}", rand::random::<u8>()));

            if self.opendal {
                let cache_dir = cache_dir.to_str().expect("Invalid cache directory");
                let builder = services::Fs::default().root(cache_dir);
                let op = Operator::new(builder)?.finish();
                IoriCache::opendal(op, "shiorico", true, None)
            } else if self.stream_dir_cache {
                IoriCache::stream_dir_file(cache_dir)?
            } else {
                IoriCache::file(cache_dir)?
            }
        })
    }
}

#[derive(Args, Clone, Debug, Default)]
pub struct DecryptOptions {
    #[clap(long = "key")]
    pub key: Option<String>,

    #[clap(long = "shaka-packager", visible_alias = "shaka")]
    pub shaka_packager_command: Option<PathBuf>,
}

#[derive(Clone, Default)]
pub struct ExtraOptions {
    /// Force Dash mode
    pub playlist_type: Option<PlaylistType>,
    pub initial_playlist_data: Option<String>,
    /// Platform identifier from InspectSource (e.g., "eplus", "niconico")
    pub platform: Option<String>,
    /// Content type from InspectSource, used for platform-specific archive handling.
    pub content_type: Option<ContentType>,
    /// Original URL from InspectSource, used for cookie refresh etc.
    pub original_url: Option<String>,
    /// Premium entitlement reported by InspectSource (e.g. Niconico Premium).
    pub premium: Option<bool>,
    pub streams_hint: Option<u32>,
}

#[derive(Args, Clone, Debug, Default)]
pub struct OutputOptions {
    #[clap(flatten)]
    pub output_mode: OutputModeOptions,

    #[clap(short, long)]
    #[clap(about_ll = "download-output-output")]
    pub output: Option<PathBuf>,

    #[clap(long = "no-recycle", visible_aliases = ["keep-segments", "pipe-keep-segments"])]
    #[clap(default_value_t = true, action = clap::ArgAction::SetFalse)]
    #[clap(about_ll = "download-output-no-recycle")]
    pub recycle: bool,

    #[clap(
        long = "merge-output",
        visible_alias = "pipe-merge-output",
        num_args = 0..=1,
        default_missing_value = "."
    )]
    #[clap(about_ll = "download-output-merge-output")]
    pub merge_output: Option<PathBuf>,

    /// Proxy server bind address (default: 127.0.0.1:8080)
    #[clap(long, default_value = "127.0.0.1:8080")]
    pub proxy_mode_listen: String,
}

#[derive(Args, Clone, Debug, Default)]
#[group(multiple = false)]
pub struct OutputModeOptions {
    #[clap(long)]
    #[clap(about_ll = "download-output-no-merge")]
    pub no_merge: bool,

    #[clap(long)]
    #[clap(about_ll = "download-output-concat")]
    pub concat: bool,

    #[clap(short = 'P', long)]
    #[clap(about_ll = "download-output-pipe")]
    pub pipe: bool,

    #[clap(short = 'M', long)]
    #[clap(about_ll = "download-output-pipe-mux")]
    pub pipe_mux: bool,

    #[clap(long)]
    #[clap(about_ll = "download-output-experimental-proxy")]
    pub proxy_mode: bool,
}

impl OutputOptions {
    pub fn into_merger(
        self,
        streams_hint: Option<u32>,
        pipe_buffer_segments: usize,
    ) -> anyhow::Result<IoriMerger<MergerType, MergerType>> {
        Ok(if self.output_mode.no_merge {
            IoriMerger::skip()
        } else if self.output_mode.proxy_mode {
            let addr: std::net::SocketAddr = self
                .proxy_mode_listen
                .parse()
                .expect("Invalid proxy mode listen address");
            IoriMerger::proxy(addr)
        } else if self.output_mode.pipe || self.output_mode.pipe_mux {
            if let Some(merge_output) = self.merge_output.as_deref() {
                if merge_output.as_os_str().is_empty() || is_merge_output_dir_hint(merge_output) {
                    anyhow::bail!(
                        "--merge-output requires a file path when the source does not provide a title"
                    );
                }
            }
            let pipe_recycle = if self.merge_output.is_some() {
                false
            } else {
                self.recycle
            };
            let pipe = if self.output_mode.pipe_mux {
                iori::merge::PipeMerger::mux_with_buffer(
                    pipe_recycle,
                    self.output.unwrap_or("-".into()),
                    None,
                    streams_hint.unwrap_or(1) > 1,
                    pipe_buffer_segments,
                )
            } else if let Some(file) = self.output {
                if file.to_string_lossy() == "-" {
                    iori::merge::PipeMerger::stdout_with_buffer(pipe_recycle, pipe_buffer_segments)
                } else {
                    iori::merge::PipeMerger::file(pipe_recycle, file)
                }
            } else {
                iori::merge::PipeMerger::stdout_with_buffer(pipe_recycle, pipe_buffer_segments)
            };

            if let Some(merge_output) = self.merge_output {
                cfg_if::cfg_if! {
                    if #[cfg(feature = "ffmpeg")] {
                        let auto = iori::merge::AutoMerger::new(
                            merge_output,
                            self.recycle,
                            iori_ffmpeg::FFmpegMerger,
                            iori_ffmpeg::FFmpegMerger,
                        );
                    } else {
                        let auto = iori::merge::AutoMerger::mkvmerge(merge_output, self.recycle)?;
                    }
                }
                IoriMerger::pipe_and_auto(pipe, auto)
            } else {
                IoriMerger::Pipe(pipe)
            }
        } else if self.merge_output.is_some() {
            anyhow::bail!("--merge-output can only be used with --pipe or --pipe-mux");
        } else if let Some(mut output) = self.output {
            if output.exists() {
                log::warn!("Output file exists. Will add suffix automatically.");
                let original_extension = output.extension();
                let new_extension = match original_extension {
                    Some(ext) => format!("{}.ts", ext.to_str().unwrap()),
                    None => "ts".to_string(),
                };
                output = output.with_extension(new_extension);
            }

            if self.output_mode.concat {
                IoriMerger::concat(output, self.recycle)
            } else {
                cfg_if::cfg_if! {
                    if #[cfg(feature = "ffmpeg")] {
                        IoriMerger::auto(output, self.recycle, iori_ffmpeg::FFmpegMerger, iori_ffmpeg::FFmpegMerger)
                    } else {
                        IoriMerger::mkvmerge(output, self.recycle)?
                    }
                }
            }
        } else {
            anyhow::bail!("Output file must be specified unless --pipe or --no-merge is used");
        })
    }
}

fn is_merge_output_dir_hint(path: &std::path::Path) -> bool {
    path.is_dir()
        || path
            .to_string_lossy()
            .ends_with(std::path::MAIN_SEPARATOR)
        || path.to_string_lossy().ends_with('/')
}

type ShioriDownloadCommand = DownloadCommand<InspectorOptions>;

struct DownloadInspectorArguments<'a, T> {
    inner: &'a T,
    wait: bool,
    skip_title: bool,
}

impl<T: InspectorArguments> InspectorArguments for DownloadInspectorArguments<'_, T> {
    fn get_string(&self, argument: &'static str) -> Option<String> {
        self.inner.get_string(argument)
    }

    fn get_boolean(&self, argument: &'static str) -> bool {
        match argument {
            "shiori-wait" => self.wait,
            "shiori-skip-title" => self.skip_title,
            _ => self.inner.get_boolean(argument),
        }
    }
}

#[handler(ShioriDownloadCommand)]
pub async fn download(me: ShioriDownloadCommand, _shiori_args: ShioriArgs) -> anyhow::Result<()> {
    tracing::info!("Loading URL: {}", me.url);
    let shiori_context = ShioriContext::new(me.http.clone().into_client(&me.url));
    let wait_interval = me
        .wait_interval
        .map(NonZeroU64::get)
        .unwrap_or(DEFAULT_WAIT_INTERVAL_SECONDS);
    let inspector = get_default_external_inspector();
    let inspector = if me.wait {
        inspector.wait_for(wait_interval)
    } else {
        inspector
    };
    let merge_output_needs_title = me
        .output
        .merge_output
        .as_deref()
        .is_some_and(|p| p.as_os_str().is_empty() || is_merge_output_dir_hint(p));
    let skip_title = !merge_output_needs_title
        && (me.output.output.is_some()
            || me.output.output_mode.pipe
            || me.output.output_mode.pipe_mux
            || me.output.output_mode.no_merge
            || me.output.output_mode.proxy_mode);
    let inspector_arguments = DownloadInspectorArguments {
        inner: &me.inspector_options,
        wait: me.wait,
        skip_title,
    };
    let (_, data) = inspector
        .inspect(&shiori_context, &me.url, &inspector_arguments, |c| {
            tracing::warn!("Selecting inspector candidates is not implemented yet. Falling back to the first candidate.");
            c.into_iter().next().unwrap()
        })
        .await?;

    let playlist_downloads: Vec<ShioriDownloadCommand> =
        data.into_iter().map(|r| r.into()).collect();
    tracing::info!("Found {} playlist(s)", playlist_downloads.len());

    for playlist in playlist_downloads {
        let command: ShioriDownloadCommand = playlist;
        let cmd = me.clone().merge(command);
        cmd.download(spawn_ctrlc_handler()).await?;
    }
    Ok(())
}

impl<Ext> From<InspectPlaylist> for DownloadCommand<Ext>
where
    Ext: Args + Clone + Default + Send + Sync + 'static,
{
    fn from(data: InspectPlaylist) -> Self {
        Self {
            http: HttpOptions {
                headers: data.headers,
                cookies: data.cookies,
                ..Default::default()
            },
            decrypt: DecryptOptions {
                key: data.key,
                ..Default::default()
            },
            cache: CacheOptions {
                // Enable in-memory cache if the playlist is raw and has initial playlist data
                in_memory_cache: matches!(data.playlist_type, PlaylistType::RawData)
                    && data.initial_playlist_data.is_some(),
                ..Default::default()
            },
            extra: ExtraOptions {
                playlist_type: Some(data.playlist_type),
                initial_playlist_data: data.initial_playlist_data,
                platform: data.source.as_ref().map(|s| s.platform.clone()),
                content_type: data.source.as_ref().map(|s| s.content_type.clone()),
                original_url: data.source.as_ref().and_then(|s| s.original_url.clone()),
                premium: data.source.as_ref().and_then(|s| s.premium),
                streams_hint: data.streams_hint,
            },
            output: OutputOptions {
                output: data.title.map(|title| sanitize(&title).into()),
                output_mode: OutputModeOptions {
                    pipe_mux: data.streams_hint.unwrap_or(1) > 1,
                    ..Default::default()
                },
                ..Default::default()
            },
            tui: false,
            no_tui: false,
            url: data.playlist_url,

            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shiori_plugin::InspectSource;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn explicit_user_agent_and_referer_reach_http_server() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/playlist.m3u8", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 1024];
            while !request.ends_with(b"\r\n\r\n") {
                let count = stream.read(&mut buffer).await.unwrap();
                assert_ne!(count, 0, "request ended before headers");
                request.extend_from_slice(&buffer[..count]);
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            String::from_utf8(request).unwrap()
        });
        let http = HttpOptions {
            headers: vec![
                "uSeR-aGeNt: CustomPlayer/1.0".to_string(),
                "Referer: https://fixture.example/program".to_string(),
            ],
            timeout: 5,
            ..Default::default()
        }
        .into_client(&url);
        http.client()
            .get(&url)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let request = tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .unwrap()
            .unwrap();
        let headers: HeaderMap = request
            .lines()
            .skip(1)
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| {
                (
                    HeaderName::from_str(name).unwrap(),
                    HeaderValue::from_str(value.trim()).unwrap(),
                )
            })
            .collect();
        assert_eq!(headers[USER_AGENT], "CustomPlayer/1.0");
        assert_eq!(
            headers[reqwest::header::REFERER],
            "https://fixture.example/program"
        );
    }

    #[test]
    fn inspect_title_becomes_a_sanitized_default_output_name() {
        let title = "【ゲスト/A:B】 #11";
        let command = DownloadCommand::<InspectorOptions>::from(InspectPlaylist {
            title: Some(title.to_string()),
            playlist_url: "https://example.test/live.m3u8".to_string(),
            playlist_type: PlaylistType::HLS,
            ..Default::default()
        });

        let output = command.output.output.unwrap();
        let output_name = output.to_string_lossy();
        assert!(output_name.contains("ゲスト"));
        assert!(!output_name.contains('/'));
        assert!(!output_name.contains(':'));
    }

    #[test]
    fn dual_cursor_is_gated_by_niconico_premium() {
        assert!(!resolve_dual_cursor(false, Some("niconico"), Some(true), false).unwrap());
        assert!(resolve_dual_cursor(true, Some("niconico"), Some(true), false).unwrap());
        assert!(!resolve_dual_cursor(true, Some("niconico"), Some(true), true).unwrap());
        assert!(resolve_dual_cursor(true, Some("niconico"), Some(false), false).is_err());
        // Platforms that do not report entitlement stay on the previous behaviour.
        assert!(resolve_dual_cursor(true, Some("eplus"), Some(false), false).unwrap());
        assert!(resolve_dual_cursor(true, Some("niconico"), None, false).unwrap());
    }

    #[test]
    fn inspect_source_premium_reaches_the_download_command() {
        let command = DownloadCommand::<InspectorOptions>::from(InspectPlaylist {
            playlist_url: "https://example.test/live.m3u8".to_string(),
            playlist_type: PlaylistType::HLS,
            source: Some(InspectSource::new("niconico", ContentType::Archive).with_premium(false)),
            ..Default::default()
        });

        assert_eq!(command.extra.platform.as_deref(), Some("niconico"));
        assert_eq!(command.extra.premium, Some(false));
        let dual_cursor = resolve_dual_cursor(
            true,
            command.extra.platform.as_deref(),
            command.extra.premium,
            false,
        );
        assert!(dual_cursor.is_err());
    }

    #[test]
    fn merge_output_supports_auto_title_and_dir_hint() {
        let from = DownloadCommand::<InspectorOptions>::from(InspectPlaylist {
            title: Some("Sheeta Live #1".to_string()),
            playlist_url: "https://example.test/live.m3u8".to_string(),
            playlist_type: PlaylistType::HLS,
            ..Default::default()
        });

        let mut auto_cmd = DownloadCommand::<InspectorOptions>::default();
        auto_cmd.output.output_mode.pipe_mux = true;
        auto_cmd.output.output = Some(PathBuf::from("rtmp://example.test/live"));
        auto_cmd.output.merge_output = Some(PathBuf::from(""));
        let merged = auto_cmd.merge(from.clone());
        assert_eq!(
            merged.output.merge_output.as_deref(),
            Some(std::path::Path::new("Sheeta Live 1"))
        );

        let mut dir_cmd = DownloadCommand::<InspectorOptions>::default();
        dir_cmd.output.output_mode.pipe_mux = true;
        dir_cmd.output.output = Some(PathBuf::from("rtmp://example.test/live"));
        dir_cmd.output.merge_output = Some(PathBuf::from("records/"));
        let merged = dir_cmd.merge(from.clone());
        assert_eq!(
            merged.output.merge_output.as_deref(),
            Some(std::path::Path::new("records/Sheeta Live 1"))
        );

        let mut explicit_cmd = DownloadCommand::<InspectorOptions>::default();
        explicit_cmd.output.output_mode.pipe_mux = true;
        explicit_cmd.output.output = Some(PathBuf::from("rtmp://example.test/live"));
        explicit_cmd.output.merge_output = Some(PathBuf::from("record.mkv"));
        let merged = explicit_cmd.merge(from);
        assert_eq!(
            merged.output.merge_output.as_deref(),
            Some(std::path::Path::new("record.mkv"))
        );

        let empty_opts = OutputOptions {
            output_mode: OutputModeOptions {
                pipe_mux: true,
                ..Default::default()
            },
            output: Some(PathBuf::from("rtmp://example.test/live")),
            merge_output: Some(PathBuf::from("")),
            ..Default::default()
        };
        assert!(empty_opts.into_merger(Some(1), 3).is_err());
    }

    #[test]
    fn merge_output_cli_accepts_flag_without_value() {
        let cmd = DownloadCommand::<InspectorOptions>::try_parse_from([
            "download",
            "https://example.test/live",
            "--no-tui",
            "-M",
            "-o",
            "rtmp://example.test/live",
            "--initial-segments",
            "3",
            "--wait",
            "--keep-segments",
            "--merge-output",
        ])
        .unwrap();
        assert_eq!(
            cmd.output.merge_output.as_deref(),
            Some(std::path::Path::new("."))
        );

        let from = DownloadCommand::<InspectorOptions>::from(InspectPlaylist {
            title: Some("Sheeta Live #1".to_string()),
            playlist_url: "https://example.test/live.m3u8".to_string(),
            playlist_type: PlaylistType::HLS,
            ..Default::default()
        });
        let merged = cmd.merge(from);
        assert_eq!(
            merged.output.merge_output.as_deref(),
            Some(std::path::Path::new("Sheeta Live 1"))
        );
    }
}
