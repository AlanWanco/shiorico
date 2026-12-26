mod auto;
mod concat;
mod pipe;
#[cfg(feature = "proxy")]
mod proxy;
mod skip;

pub use auto::{AutoMerger, MkvmergeMerger};
pub use concat::ConcatAfterMerger;
pub use pipe::PipeMerger;
#[cfg(feature = "proxy")]
pub use proxy::ProxyMerger;
pub use skip::SkipMerger;
use tokio::io::AsyncWrite;

use crate::{SegmentFormat, SegmentInfo, cache::CacheSource, error::IoriResult};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

pub trait Merger {
    /// Result of the merge.
    type Result: Send + Sync + 'static;

    /// Optional cancellation handle for external output workers. This must be
    /// usable without locking the merger (finish may be waiting for a child).
    fn cancellation_token(&self) -> Option<tokio_util::sync::CancellationToken> {
        None
    }

    /// Add a segment to the merger.
    ///
    /// This method might not be called in order of segment sequence.
    /// Implementations should handle order of segments by calling
    /// [StreamingSegment::sequence].
    fn update(
        &mut self,
        segment: SegmentInfo,
        cache: impl CacheSource,
    ) -> impl Future<Output = IoriResult<()>> + Send;

    /// Tell the merger that a segment has failed to download.
    fn fail(
        &mut self,
        segment: SegmentInfo,
        cache: impl CacheSource,
    ) -> impl Future<Output = IoriResult<()>> + Send;

    fn finish(
        &mut self,
        cache: impl CacheSource,
    ) -> impl Future<Output = IoriResult<Self::Result>> + Send;
}

pub enum IoriMerger<C, M> {
    Pipe(PipeMerger),
    PipeAndAuto(PipeMerger, AutoMerger<C, M>),
    Skip(SkipMerger),
    Concat(ConcatAfterMerger),
    Auto(AutoMerger<C, M>),
    #[cfg(feature = "proxy")]
    Proxy(ProxyMerger),
}

impl<C, M> IoriMerger<C, M> {
    pub fn pipe(recycle: bool) -> Self {
        Self::Pipe(PipeMerger::stdout(recycle))
    }

    pub fn pipe_with_buffer(recycle: bool, buffer_segments: usize) -> Self {
        Self::Pipe(PipeMerger::stdout_with_buffer(recycle, buffer_segments))
    }

    pub fn pipe_to_writer(
        writer: impl AsyncWrite + Unpin + Send + Sync + 'static,
        recycle: bool,
    ) -> Self {
        Self::Pipe(PipeMerger::writer(recycle, writer))
    }

    pub fn pipe_to_file(output_file: PathBuf, recycle: bool) -> Self {
        Self::Pipe(PipeMerger::file(recycle, output_file))
    }

    pub fn pipe_mux(output_file: PathBuf, recycle: bool, extra_commands: Option<String>) -> Self {
        Self::pipe_mux_with_audio(output_file, recycle, extra_commands, false)
    }

    pub fn pipe_mux_with_audio(
        output_file: PathBuf,
        recycle: bool,
        extra_commands: Option<String>,
        has_audio: bool,
    ) -> Self {
        Self::Pipe(PipeMerger::mux(
            recycle,
            output_file,
            extra_commands,
            has_audio,
        ))
    }

    pub fn pipe_mux_with_audio_buffer(
        output_file: PathBuf,
        recycle: bool,
        extra_commands: Option<String>,
        has_audio: bool,
        buffer_segments: usize,
    ) -> Self {
        Self::Pipe(PipeMerger::mux_with_buffer(
            recycle,
            output_file,
            extra_commands,
            has_audio,
            buffer_segments,
        ))
    }

    pub fn skip() -> Self {
        Self::Skip(SkipMerger)
    }

    pub fn concat(output_file: PathBuf, recycle: bool) -> Self {
        Self::Concat(ConcatAfterMerger::new(output_file, recycle))
    }

    #[cfg(feature = "proxy")]
    pub fn proxy(addr: std::net::SocketAddr) -> Self {
        Self::Proxy(ProxyMerger::new(addr))
    }
}

impl IoriMerger<MkvmergeMerger, MkvmergeMerger> {
    pub fn mkvmerge(output_file: PathBuf, recycle: bool) -> IoriResult<Self> {
        Ok(Self::Auto(AutoMerger::mkvmerge(output_file, recycle)?))
    }
}

impl<C, M> IoriMerger<C, M> {
    pub fn auto(output_file: PathBuf, recycle: bool, concat_merger: C, merge_merger: M) -> Self {
        Self::Auto(AutoMerger::new(
            output_file,
            recycle,
            concat_merger,
            merge_merger,
        ))
    }

    pub fn pipe_and_auto(pipe: PipeMerger, auto: AutoMerger<C, M>) -> Self {
        Self::PipeAndAuto(pipe, auto)
    }
}

impl<C, M> Merger for IoriMerger<C, M>
where
    C: AutoMergerConcat + Send,
    M: AutoMergerMerge + Send,
{
    type Result = (); // TODO: merger might have different result types

    fn cancellation_token(&self) -> Option<tokio_util::sync::CancellationToken> {
        match self {
            Self::Pipe(merger) | Self::PipeAndAuto(merger, _) => merger.cancellation_token(),
            _ => None,
        }
    }

    async fn update(&mut self, segment: SegmentInfo, cache: impl CacheSource) -> IoriResult<()> {
        match self {
            Self::Pipe(merger) => merger.update(segment, cache).await,
            Self::PipeAndAuto(pipe, auto) => {
                let cache = Arc::new(cache);
                let pipe_result = pipe.update(segment.clone(), cache.clone()).await;
                auto.update(segment, cache).await?;
                pipe_result
            }
            Self::Skip(merger) => merger.update(segment, cache).await,
            Self::Concat(merger) => merger.update(segment, cache).await,
            Self::Auto(merger) => merger.update(segment, cache).await,
            #[cfg(feature = "proxy")]
            Self::Proxy(merger) => merger.update(segment, cache).await,
        }
    }

    async fn fail(&mut self, segment: SegmentInfo, cache: impl CacheSource) -> IoriResult<()> {
        match self {
            Self::Pipe(merger) => merger.fail(segment, cache).await,
            Self::PipeAndAuto(pipe, auto) => {
                let cache = Arc::new(cache);
                let pipe_result = pipe.fail(segment.clone(), cache.clone()).await;
                auto.fail(segment, cache).await?;
                pipe_result
            }
            Self::Skip(merger) => merger.fail(segment, cache).await,
            Self::Concat(merger) => merger.fail(segment, cache).await,
            Self::Auto(merger) => merger.fail(segment, cache).await,
            #[cfg(feature = "proxy")]
            Self::Proxy(merger) => merger.fail(segment, cache).await,
        }
    }

    async fn finish(&mut self, cache: impl CacheSource) -> IoriResult<Self::Result> {
        match self {
            Self::Pipe(merger) => merger.finish(cache).await,
            Self::PipeAndAuto(pipe, auto) => {
                let cache = Arc::new(cache);
                let pipe_result = pipe.finish(cache.clone()).await;
                if let Err(err) = &pipe_result {
                    tracing::warn!("Pipe output finished with error ({err}); continuing post-merge.");
                }
                auto.finish(cache).await?;
                pipe_result
            }
            Self::Skip(merger) => merger.finish(cache).await,
            Self::Concat(merger) => merger.finish(cache).await,
            Self::Auto(merger) => merger.finish(cache).await,
            #[cfg(feature = "proxy")]
            Self::Proxy(merger) => merger.finish(cache).await,
        }
    }
}

pub trait AutoMergerConcat {
    fn format(&self) -> SegmentFormat;

    fn concat<O>(
        &mut self,
        segments: &[&SegmentInfo],
        cache: &impl CacheSource,
        output_path: O,
    ) -> impl Future<Output = IoriResult<()>> + Send
    where
        O: AsRef<Path> + Send;
}

pub trait AutoMergerMerge {
    fn format(&self) -> SegmentFormat;

    fn merge<O>(
        &mut self,
        tracks: Vec<PathBuf>,
        output: O,
    ) -> impl Future<Output = IoriResult<()>> + Send
    where
        O: AsRef<Path> + Send;
}

impl AutoMergerConcat for () {
    fn format(&self) -> SegmentFormat {
        SegmentFormat::Mpeg2TS
    }

    async fn concat<O>(&mut self, _: &[&SegmentInfo], _: &impl CacheSource, _: O) -> IoriResult<()>
    where
        O: AsRef<Path> + Send,
    {
        Ok(())
    }
}

impl AutoMergerMerge for () {
    fn format(&self) -> SegmentFormat {
        SegmentFormat::Mpeg2TS
    }

    async fn merge<O>(&mut self, _: Vec<PathBuf>, _: O) -> IoriResult<()>
    where
        O: AsRef<Path> + Send,
    {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{StreamType, cache::memory::MemoryCacheSource};
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn pipe_and_auto_pipes_and_merges_segments() -> IoriResult<()> {
        let cache = Arc::new(MemoryCacheSource::new());
        let mut dir = std::env::temp_dir();
        dir.push(format!(
            "shiorico_pipe_and_auto_test_{}",
            rand::random::<u64>()
        ));
        tokio::fs::create_dir_all(&dir).await?;
        let merge_output = dir.join("merged.ts");

        let (pipe_tx, mut pipe_rx) = tokio::io::duplex(1024);
        let pipe = PipeMerger::writer(false, pipe_tx);
        let auto = AutoMerger::new(merge_output.clone(), false, (), ());
        let mut merger = IoriMerger::pipe_and_auto(pipe, auto);

        let reader_task = tokio::spawn(async move {
            let mut buf = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut pipe_rx, &mut buf).await?;
            Ok::<_, std::io::Error>(buf)
        });

        for (seq, payload) in [(0, b"AAA".as_slice()), (1, b"BBB".as_slice())] {
            let segment = SegmentInfo {
                stream_id: 0,
                sequence: seq,
                file_name: format!("{seq}.ts"),
                stream_type: StreamType::Video,
                format: SegmentFormat::Mpeg2TS,
                ..Default::default()
            };
            let mut writer = cache.open_writer(&segment).await?.unwrap();
            writer.write_all(payload).await?;
            writer.shutdown().await?;
            drop(writer);
            merger.update(segment, cache.clone()).await?;
        }

        merger.finish(cache).await?;

        let piped = reader_task.await.unwrap()?;
        assert_eq!(piped, b"AAABBB");

        let merged = tokio::fs::read(&merge_output).await?;
        assert_eq!(merged, b"AAABBB");

        let _ = tokio::fs::remove_dir_all(&dir).await;
        Ok(())
    }
}
