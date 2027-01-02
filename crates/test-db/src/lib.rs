mod docker;
mod local;

use anyhow::{Context, Result, bail};
use docker::Container;
use local::LocalServer;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};
use sqlx::{ConnectOptions, MySqlPool};
use std::str::FromStr;
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const URL_VAR: &str = "TEST_DATABASE_URL";
const READY_TIMEOUT: Duration = Duration::from_secs(60);

static SHARED: Mutex<Weak<Server>> = Mutex::const_new(Weak::new());

struct Server {
    options: MySqlConnectOptions,
    _host: Option<Box<dyn Send + Sync>>,
}

impl Server {
    async fn shared() -> Arc<Self> {
        let mut shared = SHARED.lock().await;
        if let Some(server) = shared.upgrade() {
            return server;
        }
        let server = Arc::new(Self::start().await.unwrap());
        *shared = Arc::downgrade(&server);
        server
    }

    async fn start() -> Result<Self> {
        if let Ok(url) = std::env::var(URL_VAR) {
            return Ok(Self {
                options: MySqlConnectOptions::from_str(&url).context(URL_VAR)?,
                _host: None,
            });
        }
        let local = match Self::start_local().await {
            Ok(server) => return Ok(server),
            Err(e) => e,
        };
        match Self::start_docker().await {
            Ok(server) => Ok(server),
            Err(docker) => bail!(
                "no test database: set {URL_VAR}, install mariadbd or start Docker\nmariadbd: {local:#}\nDocker: {docker:#}"
            ),
        }
    }

    async fn start_local() -> Result<Self> {
        let mut server = LocalServer::start()?;
        let options = server.options();
        wait_for_ready(&options, || server.check_running()).await?;
        Ok(Self {
            options,
            _host: Some(Box::new(server)),
        })
    }

    async fn start_docker() -> Result<Self> {
        let container = Container::start().await?;
        let options = container.options().await?;
        wait_for_ready(&options, || Ok(())).await?;
        Ok(Self {
            options,
            _host: Some(Box::new(container)),
        })
    }
}

async fn wait_for_ready(
    options: &MySqlConnectOptions,
    mut check_running: impl FnMut() -> Result<()>,
) -> Result<()> {
    let deadline = Instant::now() + READY_TIMEOUT;
    loop {
        check_running()?;
        let attempt = MySqlPoolOptions::new()
            .max_connections(1)
            .acquire_timeout(Duration::from_secs(2))
            .connect_with(options.clone())
            .await;
        match attempt {
            Ok(pool) => {
                pool.close().await;
                return Ok(());
            }
            Err(e) if Instant::now() >= deadline => {
                return Err(e).context(format!("not ready within {READY_TIMEOUT:?}"));
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

fn block_on_thread(work: impl Future<Output = ()> + Send + 'static) {
    let _ = std::thread::spawn(move || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(work)
    })
    .join();
}

pub struct TestDb {
    pub name: String,
    pub pool: MySqlPool,
    server: Arc<Server>,
}

impl TestDb {
    pub fn url(&self) -> String {
        self.server
            .options
            .clone()
            .database(&self.name)
            .to_url_lossy()
            .to_string()
    }

    pub async fn new() -> Self {
        let server = Server::shared().await;
        let name = format!("zst_{}", uuid::Uuid::new_v4().simple());
        let admin = MySqlPool::connect_with(server.options.clone())
            .await
            .unwrap();
        sqlx::query(&format!("create database {name}"))
            .execute(&admin)
            .await
            .unwrap();
        admin.close().await;
        let pool = MySqlPool::connect_with(server.options.clone().database(&name))
            .await
            .unwrap();
        Self { name, pool, server }
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        let options = self.server.options.clone();
        let drop_database = format!("drop database {}", self.name);
        block_on_thread(async move {
            if let Ok(admin) = MySqlPool::connect_with(options).await {
                let _ = sqlx::query(&drop_database).execute(&admin).await;
            }
        });
    }
}
