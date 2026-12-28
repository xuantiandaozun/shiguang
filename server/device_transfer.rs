//! Shared by both endpoints. Only independent, immutable OSS parts can be retried.
use anyhow::{bail, Context, Result};
use futures_util::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use shiguang_protocol::{relay_object, RELAY_PART_SIZE};
use std::{path::Path, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

pub const LIMIT: u64 = 5 * 1024 * 1024 * 1024;
const PARALLEL: usize = 3;
#[derive(Serialize, Deserialize, Clone)]
pub struct Ticket {
    pub id: String,
    pub size: u64,
    pub url: Option<String>,
    #[serde(default)]
    pub parts: Vec<String>,
    pub secret: Option<String>,
}

impl Ticket {
    pub fn oss(&self) -> bool {
        self.url.is_some() || !self.parts.is_empty()
    }
    fn count(&self) -> u64 {
        self.parts.len().max(1) as u64
    }
    fn length(&self, index: u64) -> u64 {
        if self.parts.is_empty() {
            self.size
        } else {
            (self.size - index * RELAY_PART_SIZE).min(RELAY_PART_SIZE)
        }
    }
    fn client(&self) -> Result<reqwest::Client> {
        if self.size > LIMIT
            || self.id.len() != 32
            || !self.id.bytes().all(|b| b.is_ascii_hexdigit())
        {
            bail!("传输任务无效");
        }
        if self.size >= 1024 * 1024 && !self.oss() {
            bail!("大文件缺少 OSS 中转地址");
        }
        if !self.parts.is_empty()
            && (self.url.is_some() || self.count() != self.size.div_ceil(RELAY_PART_SIZE))
        {
            bail!("分片数量不正确");
        }
        if self.size > RELAY_PART_SIZE && self.parts.is_empty() {
            bail!("请更新服务端以支持分片传输");
        }
        Ok(reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(600))
            .read_timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(12))
            .build()?)
    }
    fn request(
        &self,
        client: &reqwest::Client,
        base: &str,
        index: u64,
        method: reqwest::Method,
    ) -> Result<reqwest::RequestBuilder> {
        if let Some(url) = self.parts.get(index as usize).or(self.url.as_ref()) {
            let parsed = reqwest::Url::parse(url).context("OSS 地址无效")?;
            if parsed.scheme() != "https"
                || parsed.host_str()
                    != Some("shiguang-device-relay-1462059990432848.oss-cn-chengdu.aliyuncs.com")
                || parsed.path() != format!("/transfers/{}", relay_object(&self.id, index))
            {
                bail!("OSS 地址与任务不匹配");
            }
            return Ok(client.request(method, parsed));
        }
        if self.oss() {
            bail!("缺少分片地址");
        }
        Ok(client
            .request(method, format!("{base}/blob/{}", self.id))
            .bearer_auth(self.secret.as_deref().context("缺少传输凭据")?))
    }
}

// A PUT always resends the same bytes under the same object key. Never retry a control
// request or replay an application-level file write after an ambiguous response.
async fn part(
    request: reqwest::RequestBuilder,
    index: u64,
    expected: Option<u64>,
    oss: bool,
) -> Result<Vec<u8>> {
    for attempt in 0..=4 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(500 << (attempt - 1))).await;
        }
        let result = request.try_clone().context("无法重试分片")?.send().await;
        if let Ok(mut response) = result {
            let status = response.status();
            if status.is_success() {
                if let Some(size) = expected {
                    let mut data = Vec::with_capacity(size as usize);
                    while let Ok(Some(chunk)) = response.chunk().await {
                        if data.len() + chunk.len() > size as usize {
                            bail!("下载大小异常");
                        }
                        data.extend_from_slice(&chunk);
                    }
                    if data.len() == size as usize {
                        return Ok(data);
                    }
                } else {
                    return Ok(Vec::new());
                }
            } else if !status.is_server_error() && !matches!(status.as_u16(), 408 | 429) {
                bail!("第 {} 片中转失败：{status}", index + 1);
            }
        }
        if !oss {
            break;
        }
    }
    bail!("第 {} 片传输中断，请检查网络", index + 1)
}

pub async fn send(
    ticket: &Ticket,
    base: &str,
    path: &Path,
    progress: impl Fn(u64),
) -> Result<String> {
    let client = ticket.client()?;
    let mut file = tokio::fs::File::open(path).await?;
    let meta = file.metadata().await?;
    if !meta.is_file() || meta.len() != ticket.size {
        bail!("源文件大小已变化或不是普通文件");
    }
    let mut hash = Sha256::new();
    let mut pending = tokio::task::JoinSet::new();
    let mut done = 0;
    for index in 0..ticket.count() {
        let len = ticket.length(index);
        let mut data = vec![0; len as usize];
        file.read_exact(&mut data).await?;
        hash.update(&data);
        let request = ticket
            .request(&client, base, index, reqwest::Method::PUT)?
            .header("Content-Length", len)
            .body(data);
        let oss = ticket.oss();
        pending.spawn(async move { part(request, index, None, oss).await.map(|_| len) });
        if pending.len() >= PARALLEL {
            done += pending.join_next().await.context("分片任务已中断")???;
            progress(done);
        }
    }
    while let Some(completed) = pending.join_next().await {
        done += completed??;
        progress(done);
    }
    let after = file.metadata().await?;
    if meta.len() != after.len() || meta.modified().ok() != after.modified().ok() {
        bail!("传输期间源文件被修改，请重新传输");
    }
    Ok(hex::encode(hash.finalize()))
}

pub async fn receive(
    ticket: &Ticket,
    base: &str,
    path: &Path,
    expected: &str,
    progress: impl Fn(u64),
) -> Result<()> {
    let client = ticket.client()?;
    if path.try_exists()? {
        bail!("目标文件已存在，请换一个文件名");
    }
    let tmp = tempfile::NamedTempFile::new_in(path.parent().context("目标路径无效")?)?;
    let mut file = tokio::fs::File::from_std(tmp.reopen()?);
    let mut hash = Sha256::new();
    let mut count = 0;
    let mut chunks = stream::iter(0..ticket.count())
        .map(|index| {
            let request = ticket.request(&client, base, index, reqwest::Method::GET);
            async move { part(request?, index, Some(ticket.length(index)), ticket.oss()).await }
        })
        .buffered(PARALLEL);
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk?;
        count += chunk.len() as u64;
        hash.update(&chunk);
        file.write_all(&chunk).await?;
        progress(count);
    }
    if count != ticket.size || hex::encode(hash.finalize()) != expected {
        bail!("下载校验未通过，未保存文件");
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);
    tmp.persist_noclobber(path).map_err(|error| error.error)?;
    Ok(())
}
