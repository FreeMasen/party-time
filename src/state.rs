use std::{path::Path, sync::Arc};

use axum_macros::FromRef;
use deadpool_r2d2::Pool;
use duckdb::{Config, DuckdbConnectionManager};

type DuckManager = deadpool_r2d2::Manager<DuckdbConnectionManager>;
type DuckPool = deadpool_r2d2::Pool<DuckManager>;

#[derive(Clone, FromRef)]
pub struct AppState {
    pub signer: Arc<jsonwebtokens::Algorithm>,
    pub verifier: jsonwebtokens::Verifier,
    pub template_env: Arc<minijinja::Environment<'static>>,
    pub db: DuckPool,
}

impl AppState {
    pub fn new(
        key: Vec<u8>,
        env: minijinja::Environment<'static>,
        db_path: impl AsRef<Path>,
    ) -> Self {
        let mgr =
            DuckdbConnectionManager::file_with_flags(db_path.as_ref(), Config::default()).unwrap();
        let mgr = DuckManager::new(mgr, deadpool_r2d2::Runtime::Tokio1);
        let p = Pool::builder(mgr).build().unwrap();
        let signer =
            jsonwebtokens::Algorithm::new_rsa_pem_signer(jsonwebtokens::AlgorithmID::PS512, &key)
                .unwrap();
        let verifier = jsonwebtokens::Verifier::create().build().unwrap();
        Self {
            signer: Arc::new(signer),
            verifier,
            template_env: Arc::new(env),
            db: p,
        }
    }
}
