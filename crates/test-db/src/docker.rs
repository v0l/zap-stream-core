use crate::block_on_thread;
use anyhow::{Context, Result};
use bollard::Docker;
use bollard::container::{
    Config, CreateContainerOptions, RemoveContainerOptions, StartContainerOptions,
};
use bollard::image::CreateImageOptions;
use bollard::models::{HostConfig, PortBinding};
use futures_util::TryStreamExt;
use sqlx::mysql::MySqlConnectOptions;
use std::collections::HashMap;

const IMAGE: &str = "mariadb";
const TAG: &str = "lts";
const PORT: &str = "3306/tcp";
const ROOT_PASSWORD: &str = "root";

pub struct Container {
    docker: Docker,
    id: String,
}

impl Container {
    pub async fn start() -> Result<Self> {
        let docker = Docker::connect_with_local_defaults()?;
        docker.ping().await.context("daemon is not reachable")?;
        docker
            .create_image(
                Some(CreateImageOptions {
                    from_image: IMAGE,
                    tag: TAG,
                    ..Default::default()
                }),
                None,
                None,
            )
            .try_collect::<Vec<_>>()
            .await
            .context("pull mariadb image")?;

        let loopback = PortBinding {
            host_ip: Some("127.0.0.1".to_string()),
            host_port: Some("0".to_string()),
        };
        let config = Config {
            image: Some(format!("{IMAGE}:{TAG}")),
            env: Some(vec![format!("MARIADB_ROOT_PASSWORD={ROOT_PASSWORD}")]),
            exposed_ports: Some(HashMap::from([(PORT.to_string(), HashMap::new())])),
            host_config: Some(HostConfig {
                port_bindings: Some(HashMap::from([(PORT.to_string(), Some(vec![loopback]))])),
                ..Default::default()
            }),
            ..Default::default()
        };
        let name = format!("zst-{}", uuid::Uuid::new_v4().simple());
        let id = docker
            .create_container(
                Some(CreateContainerOptions {
                    name,
                    platform: None,
                }),
                config,
            )
            .await?
            .id;
        let container = Self { docker, id };
        container
            .docker
            .start_container(&container.id, None::<StartContainerOptions<String>>)
            .await?;
        Ok(container)
    }

    pub async fn options(&self) -> Result<MySqlConnectOptions> {
        let info = self.docker.inspect_container(&self.id, None).await?;
        let port = info
            .network_settings
            .and_then(|n| n.ports)
            .and_then(|mut p| p.remove(PORT).flatten())
            .and_then(|b| b.into_iter().find_map(|b| b.host_port))
            .context("container has no host port")?
            .parse()?;
        Ok(MySqlConnectOptions::new()
            .host("127.0.0.1")
            .port(port)
            .username("root")
            .password(ROOT_PASSWORD))
    }
}

impl Drop for Container {
    fn drop(&mut self) {
        let docker = self.docker.clone();
        let id = self.id.clone();
        block_on_thread(async move {
            let force = RemoveContainerOptions {
                force: true,
                ..Default::default()
            };
            let _ = docker.remove_container(&id, Some(force)).await;
        });
    }
}
