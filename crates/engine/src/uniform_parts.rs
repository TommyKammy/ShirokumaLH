//! 大きいファイルの書き込みを、同じ大きさのパートに分ける（計画06c）。
//!
//! R2 のマルチパートのアップロードは、最後以外のパートがすべて同じ大きさでなければ完了を `InvalidPart` で
//! 断る（S3 は最小5 MiBだけを求める）。iceberg-rust 0.11 のファイルの書き込み（opendal）は、Parquetの書き手が
//! 渡した塊をそのまま1つのパートにするので、行グループの大きさがそろわず、SF10 の `partsupp`（約545 MB）の
//! 取り込みが失敗した。書き手と opendal の間で [`PART_SIZE`] ずつに区切って渡す（opendal は、5 MiB 以上の塊を
//! バッファが空のときにそのまま1パートとして送る）。最後の残りは、閉じるときに渡す。
//!
//! 1回だけの書き込み（`Storage::write`）と読み込みなどは、そのまま下に任せる。

use std::sync::Arc;

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use futures::stream::BoxStream;
use iceberg::Result;
use iceberg::io::{
    FileMetadata, FileRead, FileWrite, InputFile, OutputFile, Storage, StorageConfig,
    StorageFactory,
};
use serde::{Deserialize, Serialize};

/// パートの大きさ。R2 と S3 の最小（5 MiB）より大きく、10,000パートで約156 GiBまで書ける。
pub const PART_SIZE: usize = 16 << 20;

/// 下の [`StorageFactory`] が作る [`Storage`] を、[`UniformPartsStorage`] で包む。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UniformPartsFactory {
    pub inner: Arc<dyn StorageFactory>,
    pub part_size: usize,
}

impl UniformPartsFactory {
    pub fn new(inner: Arc<dyn StorageFactory>) -> Self {
        UniformPartsFactory {
            inner,
            part_size: PART_SIZE,
        }
    }
}

#[typetag::serde(name = "shirokuma-uniform-parts-factory")]
impl StorageFactory for UniformPartsFactory {
    fn build(&self, config: &StorageConfig) -> Result<Arc<dyn Storage>> {
        Ok(Arc::new(UniformPartsStorage {
            inner: self.inner.build(config)?,
            part_size: self.part_size,
        }))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UniformPartsStorage {
    inner: Arc<dyn Storage>,
    part_size: usize,
}

#[async_trait]
#[typetag::serde(name = "shirokuma-uniform-parts")]
impl Storage for UniformPartsStorage {
    async fn exists(&self, path: &str) -> Result<bool> {
        self.inner.exists(path).await
    }
    async fn metadata(&self, path: &str) -> Result<FileMetadata> {
        self.inner.metadata(path).await
    }
    async fn read(&self, path: &str) -> Result<Bytes> {
        self.inner.read(path).await
    }
    async fn reader(&self, path: &str) -> Result<Box<dyn FileRead>> {
        self.inner.reader(path).await
    }
    async fn write(&self, path: &str, bs: Bytes) -> Result<()> {
        self.inner.write(path, bs).await
    }
    async fn writer(&self, path: &str) -> Result<Box<dyn FileWrite>> {
        Ok(Box::new(UniformPartsWriter::new(
            self.inner.writer(path).await?,
            self.part_size,
        )))
    }
    async fn delete(&self, path: &str) -> Result<()> {
        self.inner.delete(path).await
    }
    async fn delete_prefix(&self, path: &str) -> Result<()> {
        self.inner.delete_prefix(path).await
    }
    async fn delete_stream(&self, paths: BoxStream<'static, String>) -> Result<()> {
        self.inner.delete_stream(paths).await
    }
    fn new_input(&self, path: &str) -> Result<InputFile> {
        Ok(InputFile::new(Arc::new(self.clone()), path.to_string()))
    }
    fn new_output(&self, path: &str) -> Result<OutputFile> {
        Ok(OutputFile::new(Arc::new(self.clone()), path.to_string()))
    }
}

/// 受け取った塊をためて、`part_size` ずつ下に渡す。
pub struct UniformPartsWriter {
    inner: Box<dyn FileWrite>,
    buf: BytesMut,
    part_size: usize,
}

impl UniformPartsWriter {
    pub fn new(inner: Box<dyn FileWrite>, part_size: usize) -> Self {
        UniformPartsWriter {
            inner,
            buf: BytesMut::new(),
            part_size,
        }
    }
}

#[async_trait]
impl FileWrite for UniformPartsWriter {
    async fn write(&mut self, bs: Bytes) -> Result<()> {
        self.buf.extend_from_slice(&bs);
        while self.buf.len() >= self.part_size {
            let part = self.buf.split_to(self.part_size).freeze();
            self.inner.write(part).await?;
        }
        Ok(())
    }

    async fn close(&mut self) -> Result<FileMetadata> {
        if !self.buf.is_empty() {
            let rest = self.buf.split().freeze();
            self.inner.write(rest).await?;
        }
        self.inner.close().await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// 渡された塊の大きさを記録する書き手。
    struct Recorder(Arc<Mutex<Vec<usize>>>);

    #[async_trait]
    impl FileWrite for Recorder {
        async fn write(&mut self, bs: Bytes) -> Result<()> {
            self.0.lock().unwrap().push(bs.len());
            Ok(())
        }
        async fn close(&mut self) -> Result<FileMetadata> {
            Ok(FileMetadata {
                size: self.0.lock().unwrap().iter().sum::<usize>() as u64,
            })
        }
    }

    #[tokio::test]
    async fn uneven_writes_become_even_parts() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut w = UniformPartsWriter::new(Box::new(Recorder(Arc::clone(&seen))), 10);
        for n in [3, 4, 25, 1, 9, 2] {
            w.write(Bytes::from(vec![0u8; n])).await.unwrap();
        }
        let meta = w.close().await.unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![10, 10, 10, 10, 4]);
        assert_eq!(meta.size, 44);
    }

    #[tokio::test]
    async fn a_small_file_is_one_write() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut w = UniformPartsWriter::new(Box::new(Recorder(Arc::clone(&seen))), 10);
        w.write(Bytes::from_static(b"abc")).await.unwrap();
        w.close().await.unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![3]);
    }

    #[tokio::test]
    async fn an_empty_file_writes_nothing() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut w = UniformPartsWriter::new(Box::new(Recorder(Arc::clone(&seen))), 10);
        w.close().await.unwrap();
        assert!(seen.lock().unwrap().is_empty());
    }
}
