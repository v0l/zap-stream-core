use super::{ConnectResult, Overseer, StatsType};
use crate::egress::{EgressSegment, EgressType};
use crate::endpoint::{EndpointConfigEngine, EndpointConfigurator, VariantType};
use crate::ingress::{ConnectionInfo, IngressInfo};
use crate::listen::ListenerEndpoint;
use crate::mux::SegmentType;
use crate::pipeline::PipelineConfig;
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;
use uuid::Uuid;

#[derive(Default)]
pub(crate) struct TestOverseer {
    pub(crate) panic_on_start: bool,
    pub(crate) keys: Mutex<HashMap<Uuid, String>>,
    pub(crate) segments: Mutex<HashMap<String, usize>>,
    pub(crate) ended: Mutex<Vec<String>>,
}

impl TestOverseer {
    fn key(&self, id: &Uuid) -> String {
        let keys = self.keys.lock().unwrap();
        keys.get(id).cloned().unwrap_or_else(|| id.to_string())
    }
}

#[async_trait]
impl Overseer for TestOverseer {
    async fn check_streams(&self) -> Result<()> {
        Ok(())
    }
    async fn connect(&self, _: &ConnectionInfo) -> Result<ConnectResult> {
        Ok(ConnectResult::Allow {
            enable_stream_dump: false,
            stream_id_override: None,
        })
    }
    async fn start_stream(
        &self,
        connection: &ConnectionInfo,
        info: &IngressInfo,
    ) -> Result<PipelineConfig> {
        assert!(!self.panic_on_start, "overseer panicked on purpose");
        self.keys
            .lock()
            .unwrap()
            .insert(connection.id, connection.key.clone());
        let egress = self.get_egress(connection).await?;
        let capabilities = self.get_capabilities(connection).await?;
        let cfg = EndpointConfigEngine::get_variants_from_endpoint(info, &capabilities, &egress)?;
        Ok(PipelineConfig {
            egress: cfg.get_egress_configs(),
            variants: cfg.variants,
            ingress_info: info.clone(),
            video_src: cfg.video_src.ok_or_else(|| anyhow!("no video"))?.index,
            audio_src: cfg.audio_src.map(|s| s.index),
            plugins: vec![],
        })
    }
    async fn on_segments(
        &self,
        id: &Uuid,
        added: &Vec<EgressSegment>,
        _: &Vec<EgressSegment>,
    ) -> Result<()> {
        *self
            .segments
            .lock()
            .unwrap()
            .entry(self.key(id))
            .or_default() += added.len();
        Ok(())
    }
    async fn on_thumbnail(&self, _: &Uuid, _: usize, _: usize, _: &PathBuf) -> Result<()> {
        Ok(())
    }
    async fn on_end(&self, id: &Uuid) -> Result<()> {
        self.ended.lock().unwrap().push(self.key(id));
        Ok(())
    }
    async fn on_update(&self, _: &Uuid) -> Result<()> {
        Ok(())
    }
    async fn on_stats(&self, _: &Uuid, _: StatsType) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl EndpointConfigurator for TestOverseer {
    async fn get_capabilities(&self, _: &ConnectionInfo) -> Result<Vec<VariantType>> {
        Ok(vec![VariantType::SourceVariant])
    }
    async fn get_ingress(&self) -> Result<Vec<ListenerEndpoint>> {
        Ok(vec![])
    }
    async fn get_egress(&self, _: &ConnectionInfo) -> Result<Vec<EgressType>> {
        Ok(vec![EgressType::HLS {
            id: Uuid::nil(),
            segment_length: 1.0,
            segment_type: SegmentType::FMP4,
        }])
    }
    #[cfg(feature = "egress-moq")]
    async fn get_moq_origin(&self) -> Result<hang::moq_lite::OriginProducer> {
        Err(anyhow!("not used"))
    }
}
