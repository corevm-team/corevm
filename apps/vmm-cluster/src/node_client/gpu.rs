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

impl NodeClient {
    pub async fn gpu_allocation(
        &self,
        bdf: &str,
        change: Option<&vmm_core::gpu::AllocationRequest>,
    ) -> Result<vmm_core::gpu::Allocation, reqwest::StatusCode> {
        use reqwest::StatusCode as Code;
        if !vmm_core::gpu::valid_bdf(bdf) {
            return Err(Code::BAD_REQUEST);
        }
        let url = format!("{}/agent/gpus/{bdf}/allocation", self.base_url);
        let req = match change {
            Some(body) => self.http.put(url).json(body),
            None => self.http.get(url),
        };
        let response = req
            .header("X-Agent-Token", &self.agent_token)
            .send()
            .await
            .map_err(|_| Code::BAD_GATEWAY)?;
        match response.status() {
            Code::OK => (),
            s @ (Code::CONFLICT | Code::UNPROCESSABLE_ENTITY | Code::NOT_FOUND) => return Err(s),
            _ => return Err(Code::BAD_GATEWAY),
        }
        let reply: vmm_core::gpu::Allocation =
            response.json().await.map_err(|_| Code::BAD_GATEWAY)?;
        if reply.bdf != bdf
            || change.is_some_and(|q| {
                q.revision.checked_add(1) != Some(reply.revision) || q.policy != reply.policy
            })
        {
            return Err(Code::BAD_GATEWAY);
        }
        Ok(reply)
    }
}
