use futures::TryStreamExt;
use mongodb::bson::{DateTime, doc, oid::ObjectId};
use salvo::{
    oapi::extract::{JsonBody, QueryParam},
    prelude::*,
};
use serde::{Deserialize, Serialize};

use super::{Destination, Mode, Notifier, SETTINGS, Settings, State};
use crate::api::{ApiError, ApiResult};

#[derive(Serialize, ToSchema)]
struct Item {
    id: String,
    title: String,
    entry_id: String,
    created_at: String,
    read: bool,
    delivery: &'static str,
}

#[derive(Serialize, ToSchema)]
struct Page {
    items: Vec<Item>,
    next: Option<String>,
}

#[derive(Deserialize, ToSchema)]
struct Read {
    id: Option<String>,
}

#[derive(Serialize, Deserialize, ToSchema)]
struct Policy<T> {
    mode: Mode,
    destinations: Vec<T>,
    always: Vec<String>,
    order: Vec<String>,
}

#[derive(Serialize, ToSchema)]
struct PublicDestination {
    id: String,
    kind: String,
    endpoint: String,
    target: String,
    sender: String,
    credential_set: bool,
}

#[derive(Deserialize, ToSchema)]
struct InputDestination {
    id: String,
    kind: String,
    endpoint: String,
    target: String,
    sender: String,
    credential: Option<String>,
}

fn store(depot: &Depot) -> &Notifier {
    depot.get_typed().expect("notification store injected")
}
fn invalid(reason: impl Into<String>) -> ApiError {
    ApiError::InvalidRequest { reason: reason.into() }
}
fn id(value: &str) -> ApiResult<ObjectId> {
    ObjectId::parse_str(value).map_err(|_| invalid("Invalid notification ID"))
}

#[endpoint]
async fn list(depot: &Depot, cursor: QueryParam<String, false>) -> ApiResult<Json<Page>> {
    let mut filter = doc! { "expires": { "$gt": DateTime::now() } };
    if let Some(cursor) = cursor.into_inner() {
        filter.insert("_id", doc! { "$lt": id(&cursor)? });
    }
    let mut rows = store(depot)
        .notices
        .find(filter)
        .sort(doc! { "_id": -1 })
        .limit(31)
        .await?
        .try_collect::<Vec<_>>()
        .await?;
    let next = if rows.len() > 30 {
        rows.pop();
        rows.last().map(|notice| notice.id.to_hex())
    } else {
        None
    };
    let items = rows
        .into_iter()
        .map(|notice| {
            let delivery = [
                (State::Uncertain, "uncertain"),
                (State::Sending, "pending"),
                (State::Pending, "pending"),
                (State::Failed, "failed"),
                (State::Sent, "sent"),
                (State::Cancelled, "cancelled"),
            ]
            .into_iter()
            .find_map(|(state, label)| notice.tasks.iter().any(|t| t.state == state).then_some(label))
            .unwrap_or("none");
            Item {
                id: notice.id.to_hex(),
                title: notice.title,
                entry_id: notice.entry_id.to_hex(),
                created_at: notice.created_at.to_chrono().to_rfc3339(),
                read: notice.read,
                delivery,
            }
        })
        .collect();
    Ok(Json(Page { items, next }))
}

#[endpoint]
async fn mark_read(depot: &Depot, body: JsonBody<Read>) -> ApiResult<Json<bool>> {
    let mut filter = doc! { "read": false };
    if let Some(value) = &body.id {
        filter.insert("_id", id(value)?);
    }
    Ok(Json(
        store(depot)
            .notices
            .update_many(filter, doc! { "$set": { "read": true } })
            .await?
            .modified_count
            != 0,
    ))
}

fn public(settings: Settings) -> Policy<PublicDestination> {
    Policy {
        mode: settings.mode,
        always: settings.always,
        order: settings.order,
        destinations: settings
            .destinations
            .into_iter()
            .map(|d| PublicDestination {
                id: d.id,
                kind: d.kind,
                endpoint: d.endpoint,
                target: d.target,
                sender: d.sender,
                credential_set: !d.credential.is_empty(),
            })
            .collect(),
    }
}

#[endpoint]
async fn get_settings(depot: &Depot) -> ApiResult<Json<Policy<PublicDestination>>> {
    Ok(Json(public(store(depot).settings().await?)))
}

#[endpoint]
async fn save(depot: &Depot, body: JsonBody<Policy<InputDestination>>) -> ApiResult<Json<Policy<PublicDestination>>> {
    let store = store(depot);
    let old = store.settings().await?;
    let Policy {
        mode,
        destinations,
        always,
        order,
    } = body.0;
    let mut next = Vec::with_capacity(destinations.len());
    for d in destinations {
        let previous = old.destinations.iter().find(|previous| previous.id == d.id);
        let credential = match (d.credential, previous) {
            (Some(value), _) => value,
            (None, Some(previous)) if !previous.credential.is_empty() => {
                if previous.kind != d.kind
                    || previous.endpoint != d.endpoint
                    || previous.target != d.target
                    || previous.sender != d.sender
                {
                    return Err(invalid(
                        "Replace or clear the credential when changing a destination address",
                    ));
                }
                previous.credential.clone()
            }
            (None, _) => String::new(),
        };
        let destination = Destination {
            id: d.id,
            kind: d.kind,
            endpoint: d.endpoint,
            target: d.target,
            sender: d.sender,
            credential,
        };
        if previous.is_none() && !destination.transport().is_valid() {
            return Err(invalid("Invalid destination address or credentials"));
        }
        next.push(destination);
    }
    let settings = Settings {
        mode,
        destinations: next,
        always,
        order,
    };
    settings.validate(true).map_err(invalid)?;
    store
        .settings
        .replace_one(doc! { "_id": SETTINGS }, &settings)
        .upsert(true)
        .await?;
    Ok(Json(public(settings)))
}

pub(crate) fn router() -> Router {
    Router::with_path("notifications")
        .get(list)
        .push(Router::with_path("read").patch(mark_read))
        .push(Router::with_path("settings").get(get_settings).put(save))
}
