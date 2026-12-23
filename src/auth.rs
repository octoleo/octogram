//! The only source of chat authority is a local grant. Provider claims can
//! narrow its permissions and lifetime, but can never expand them.
use crate::{
    access::{valid_chat, Chats, Grant, Store},
    oidc::Oidc,
    Error,
};
use axum::http::{header::AUTHORIZATION, HeaderMap};

pub fn bearer(headers: &HeaderMap) -> Result<&str, Error> {
    let mut values = headers.get_all(AUTHORIZATION).iter();
    let (scheme, token) = values
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .ok_or(Error::Unauthorized)?;
    if values.next().is_some()
        || !scheme.eq_ignore_ascii_case("Bearer")
        || token.is_empty()
        || token.len() > 16384
        || token.bytes().any(|c| !c.is_ascii_graphic() || c == b',')
    {
        return Err(Error::Unauthorized);
    }
    Ok(token)
}

pub(crate) async fn authenticate(
    store: &Store,
    oidc: Option<&Oidc>,
    token: &str,
    oidc_only: bool,
) -> Result<Grant, Error> {
    let store = store.clone();
    if token.starts_with("og_") {
        if oidc_only || token.len() != 46 {
            return Err(Error::Unauthorized);
        }
        let token = token.to_owned();
        return tokio::task::spawn_blocking(move || store.lookup(&token))
            .await
            .map_err(|_| Error::Unavailable)?
            .map_err(|_| Error::Unavailable)?
            .ok_or(Error::Unauthorized);
    }
    let identity = oidc
        .ok_or(Error::Unauthorized)?
        .verify(token)
        .await
        .map_err(|_| Error::Unauthorized)?;
    let mut grant =
        tokio::task::spawn_blocking(move || store.oidc(&identity.issuer, &identity.sub))
            .await
            .map_err(|_| Error::Unavailable)?
            .map_err(|_| Error::Unavailable)?
            .ok_or(Error::Forbidden)?;
    grant.scopes.retain(|scope| identity.scopes.contains(scope));
    grant.expires = grant.expires.min(identity.expires);
    Ok(grant)
}

impl Grant {
    /// Account-wide actions cannot be delegated to a list of chat IDs.
    pub fn require_all(&self, scopes: &[&str]) -> Result<(), Error> {
        if self.chats != Chats::All || !self.has(scopes) {
            return Err(Error::Forbidden);
        }
        Ok(())
    }

    pub fn require(&self, id: i64, scopes: &[&str]) -> Result<(), Error> {
        if !valid_chat(id)
            || matches!(&self.chats, Chats::Selected(ids) if !ids.contains(&id))
            || !self.has(scopes)
        {
            return Err(Error::Forbidden);
        }
        Ok(())
    }
    pub fn has(&self, scopes: &[&str]) -> bool {
        scopes
            .iter()
            .all(|s| self.scopes.iter().any(|value| value == s))
    }
}
