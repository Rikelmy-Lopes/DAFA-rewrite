//! Loads authorized HLS keys into a per-transfer, memory-only store.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use hls_transmux::crypto::key::{
    AvailableKey, KeyClock, KeyFuture, KeyProvider, KeyRequest, KeyResolution, SecretKey,
};
use hls_transmux::SourceLocation;
use url::Url;

use super::manifest::{cancelled, check_cancel};
use super::{MediaSegment, Plan, VideoError};
use crate::logging::redact_url;
use crate::ports::net::{HttpError, HttpOrigin, HttpPort};

#[derive(Default)]
pub(super) struct Keys {
    ids: HashMap<Url, usize>,
    secrets: Vec<SecretKey>,
}

impl Keys {
    pub(super) async fn load(
        plan: &Plan,
        http: &dyn HttpPort,
        origin: Option<&HttpOrigin>,
        cancel: &AtomicBool,
    ) -> Result<Self, VideoError> {
        let mut keys = Self::default();
        for key in std::iter::once(&plan.video)
            .chain(plan.audio.iter())
            .flat_map(|track| &track.segments)
            .filter_map(|segment: &MediaSegment| segment.key.as_ref())
        {
            check_cancel(cancel)?;
            if !keys.ids.contains_key(&key.url) {
                let secret = tokio::select! {
                    biased;
                    () = cancelled(cancel) => return Err(VideoError::Cancelled),
                    result = read_key(http, origin, &key.url) => result?,
                };
                keys.ids.insert(key.url.clone(), keys.secrets.len());
                keys.secrets.push(secret);
            }
        }
        Ok(keys)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.secrets.is_empty()
    }

    pub(super) fn id(&self, url: &Url) -> Result<usize, VideoError> {
        self.ids.get(url).copied().ok_or(VideoError::Invalid)
    }
}

impl KeyProvider for Keys {
    fn resolve(&self, request: KeyRequest) -> KeyFuture<KeyResolution> {
        let key = match request.reference().location().location() {
            SourceLocation::File(path) => path
                .file_stem()
                .and_then(|name| name.to_str())
                .and_then(|name| name.parse::<usize>().ok())
                .and_then(|index| self.secrets.get(index)),
            _ => None,
        };
        let result = key
            .and_then(|key| SecretKey::new(key.expose().to_vec()).ok())
            .map(AvailableKey::aes128)
            .map_or(KeyResolution::Unavailable, KeyResolution::Available);
        Box::pin(async move { result })
    }
}

pub(super) struct Clock(pub(super) Instant);

impl KeyClock for Clock {
    fn now(&self) -> u64 {
        self.0.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
    }
}

async fn read_key(
    http: &dyn HttpPort,
    origin: Option<&HttpOrigin>,
    url: &Url,
) -> Result<SecretKey, VideoError> {
    let access_error = |endpoint, source| VideoError::KeyAccess {
        endpoint: redact_url(endpoint),
        source,
    };
    let remote = http
        .get_resource(url, None, origin)
        .await
        .map_err(|source| access_error(url, source))?;
    let mut response = remote.response;
    if response.status != 200 {
        return Err(access_error(
            &remote.final_url,
            HttpError::Status(response.status),
        ));
    }
    let mut bytes = Vec::with_capacity(16);
    while let Some(chunk) = response
        .body
        .next_chunk()
        .await
        .map_err(|source| access_error(&remote.final_url, source))?
    {
        if chunk.len() > 16 - bytes.len() {
            return Err(VideoError::Invalid);
        }
        bytes.extend_from_slice(&chunk);
    }
    SecretKey::new(bytes).map_err(|_| VideoError::Invalid)
}
