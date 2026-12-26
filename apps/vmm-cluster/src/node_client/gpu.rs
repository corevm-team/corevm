use super::NodeClient;

impl NodeClient {
    pub async fn gpu_probe(
        &self,
        check: Option<vmm_core::gpu::GpuCheck>,
    ) -> Result<serde_json::Value, ()> {
        let request = match check {
            Some(q) => self
                .http
                .post(format!("{}/agent/gpus/check", self.base_url))
                .json(&q),
            None => self.http.get(format!("{}/agent/gpus", self.base_url)),
        };
        let response = request
            .header("X-Agent-Token", &self.agent_token)
            .send()
            .await
            .map_err(|_| ())?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(());
        }
        response.json().await.map_err(|_| ())
    }
}
