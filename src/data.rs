use std::sync::Arc;

use duckdb::{Connection, Row, params};
use jsonwebtokens::Algorithm;
use minijinja::value::Object;
use serde::{Deserialize, Serialize};

use crate::state::AppState;

impl AppState {
    pub async fn lookup_token(&self, token: String) -> anyhow::Result<TokenLookup> {
        fn lookup_user(c: &mut Connection, token: String) -> anyhow::Result<TokenLookup> {
            let user_id = c.query_row(
                "SELECT user_id FROM tokens WHERE token = ?",
                &[&token],
                |r| anyhow::Result::Ok(r.get::<usize, u64>(0)?),
            )?;
            let user = c.query_row("SELECT id, name, email WHERE id = ?", &[&user_id], |v| {
                User::try_from(v)
            })?;
            Ok(TokenLookup::User(user))
        }
        self.signer.verify(self.signer.kid(), &token, self.signer.name())?;
        Ok(self
            .db
            .get()
            .await?
            .interact(|c| lookup_user(c, token))
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))??)
    }

    pub async fn store_new_user(&self, form: EnrollForm) -> anyhow::Result<User> {
        fn store_new_user(
            c: &mut Connection,
            form: EnrollForm,
            algo: Arc<Algorithm>,
        ) -> anyhow::Result<User> {
            let t = c.transaction()?;
            t.execute("INSERT INTO users VALUES(?, ?)", &[&form.name, &form.email])?;
            let user = t.query_row(
                "SELECT id, name, email FROM users where email = ?",
                &[&form.email],
                |r| User::try_from(r),
            )?;
            let token = AppState::new_jwt(&algo, &user)?;
            t.execute("INSERT INTO token (?, ?)", params![&user.id, &token])?;
            t.commit()?;
            Ok(user)
        }
        let algo = self.signer.clone();
        Ok(self
            .db
            .get()
            .await?
            .interact(|c| store_new_user(c, form, algo))
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))??)
    }

    fn new_jwt(algo: &Algorithm, user: &User) -> anyhow::Result<String> {
        let header = serde_json::json!({ "alg": algo.name() });
        let claims = serde_json::json!({
            "email": &user.email,
            "name": &user.name,
            "id": &user.id,
        });
        Ok(jsonwebtokens::encode(&header, &claims, algo)?)
    }

    pub async fn get_events(&self, page: u64) -> anyhow::Result<Vec<Event>> {
        Ok(self.db.get().await?.interact(move |c| -> anyhow::Result<Vec<Event>> {
            let mut p = c.prepare("SELECT id, title, time, location, description FROM events WHERE id > ? LIMIT 25")?;
            let mut rows = p.query(&[&(page * 25)])?;
            let mut ret = Vec::with_capacity(25);
            while let Some(r) = rows.next()? {
                ret.push(Event {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    time: r.get(2)?,
                    location: r.get(3)?,
                })
            }
            anyhow::Result::Ok(ret)
        }).await.map_err(|e| anyhow::anyhow!("{e}"))??)
    }
}

pub enum TokenLookup {
    Generic,
    User(User),
    NotFound,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct User {
    pub id: u64,
    pub name: String,
    pub email: String,
}

impl<'a> TryFrom<&Row<'a>> for User {
    type Error = duckdb::Error;
    fn try_from(r: &Row<'a>) -> Result<Self, Self::Error> {
        anyhow::Result::Ok(User {
            id: r.get(0)?,
            name: r.get(1)?,
            email: r.get(2)?,
        })
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct EnrollForm {
    pub name: String,
    pub email: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Event {
    pub id: u64,
    pub title: String,
    pub time: String,
    pub location: String,
}

impl Object for Event {}

impl From<Event> for minijinja::Value {
    fn from(value: Event) -> Self {
        minijinja::Value::from_object(value)
    }
}
