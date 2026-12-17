use forrit_core::{
    date::YearSeason,
    model::{Meta, WithId},
};
use futures::{StreamExt, TryStreamExt};
use mongodb::{
    IndexModel,
    bson::{self, doc, oid::ObjectId},
    options::IndexOptions,
};
use tap::Pipe;

use crate::{
    db::{CrudError, CrudResult, MongoResult, Storage, impl_resource},
    search::BsonMeta,
};

pub type MetaStorage = Storage<Meta, BsonMeta>;

impl_resource!(
    BsonMeta,
    sort_by bson_begin,
    field(bson_end, tv_id, title),
    index(
        IndexModel::builder()
            .keys(doc! {
                "title": "text",
                "title_translate.zh-Hans": "text",
                "title_translate.zh-Hant": "text",
                "title_translate.en": "text",
                "title_translate.ja": "text",
                "tv.name": "text",
                "tv.original_name": "text",
            })
            .options(IndexOptions::builder().name("text_search_index".to_owned()).build())
            .build()
    )
);

impl MetaStorage {
    pub async fn text_search(&self, query: &str) -> MongoResult<Option<WithId<Meta>>> {
        self.get
            .find_one(doc! { "$text": { "$search": query } })
            .await?
            .map(WithId::into)
            .pipe(Ok)
    }

    pub async fn get_by_season(&self, season: YearSeason) -> MongoResult<Vec<WithId<Meta>>> {
        let season_begin = bson::DateTime::from(season.begin());
        let season_end = bson::DateTime::from(season.end());
        let before_season = doc! { "$lt": season_begin };
        let after_season = doc! { "$gte": season_begin };
        let within_season = doc! { "$gte": &season_begin, "$lt": &season_end,};

        let filter = doc! {
          "$or": [
            { BsonMetaIdx::BSON_BEGIN : &within_season },
            { BsonMetaIdx::BSON_BEGIN : &before_season, BsonMetaIdx::BSON_END:
        &after_season },   ],
        };

        self.get
            .find(filter)
            .await?
            .map(|x| Ok(x?.into()))
            .try_collect::<Vec<_>>()
            .await
    }

    pub async fn get_latest(&self, tmdb_id: u64) -> MongoResult<Option<WithId<Meta>>> {
        self.get
            .find_one(doc! { BsonMetaIdx::TV_ID: tmdb_id as i64 })
            .sort(doc! { BsonMetaIdx::BSON_BEGIN: -1 })
            .await?
            .map(WithId::into)
            .pipe(Ok)
    }

    pub async fn get_by_title(&self, title: &str) -> MongoResult<Option<WithId<Meta>>> {
        self.get
            .find_one(doc! { BsonMetaIdx::TITLE: title })
            .await?
            .map(WithId::into)
            .pipe(Ok)
    }

    pub async fn get_by_oid(&self, oid: ObjectId) -> MongoResult<Option<WithId<Meta>>> {
        self.get.find_one(doc! { "_id": oid }).await?.map(WithId::into).pipe(Ok)
    }

    pub async fn upsert(&self, meta: Meta) -> CrudResult<()> {
        let meta = BsonMeta::try_from(meta).map_err(|error| CrudError::InvalidResource(error.to_string()))?;
        let mut fields = bson::serialize_to_document(&meta)?;
        // Users can edit or clear these settings during matching.
        let mut on_insert = doc! {};
        for field in ["subscription", "season_override"] {
            on_insert.insert(field, fields.remove(field));
        }
        let update = doc! { "$set": fields, "$setOnInsert": on_insert };
        self.set
            .update_one(doc! { BsonMetaIdx::TITLE: &meta.title }, update)
            .upsert(true)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use bangumi_data::Language;
    use forrit_core::{
        date::{Season, YearSeason},
        model::{Meta, SeasonOverride},
    };
    use mongodb::{Client, Database, bson::oid::ObjectId};
    use serde_json::json;

    use super::MetaStorage;
    use crate::{db::CrudHandler, search::Search};

    async fn test_store() -> (Database, MetaStorage) {
        let url = std::env::var("FORRIT_TEST_MONGODB_URL").unwrap();
        let client = Client::with_uri_str(url).await.unwrap();
        let db = client.database(&format!("resolver_test_{}", ObjectId::new()));
        let store = MetaStorage::new(db.collection("meta")).await.unwrap();
        (db, store)
    }

    fn indexed() -> Meta {
        let item = serde_json::from_value(json!({
            "title": "Series",
            "titleTranslate": { "en": ["First title"] },
            "type": "tv",
            "lang": "ja",
            "officialSite": "https://example.invalid",
            "sites": []
        }))
        .unwrap();
        Meta::new(item, None, None)
    }

    fn subscribed() -> Meta {
        let mut meta = indexed();
        meta.subscription = Some(serde_json::from_value(json!({ "groups": "all", "include": "1080p" })).unwrap());
        meta.season_override = Some(SeasonOverride {
            name: "Specials".into(),
            number: 4,
        });
        meta
    }

    #[tokio::test]
    #[ignore = "requires an isolated MongoDB instance via FORRIT_TEST_MONGODB_URL"]
    async fn reindex_keeps_user_edits_made_during_matching() {
        let (db, store) = test_store().await;
        store.upsert(indexed()).await.unwrap();

        for edit in [subscribed(), indexed()] {
            let stale = store.get_by_title(&edit.title).await.unwrap().unwrap();
            store.update(stale.id, edit.clone()).await.unwrap();
            store.upsert(stale.inner).await.unwrap();
            assert_eq!(store.get_by_oid(stale.id).await.unwrap().unwrap().inner, edit);
        }
        db.drop().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires an isolated MongoDB instance via FORRIT_TEST_MONGODB_URL"]
    async fn reindex_refreshes_search_and_air_dates_without_resetting_user_settings() {
        let (db, store) = test_store().await;
        let original = subscribed();
        store.upsert(original.clone()).await.unwrap();
        let saved = store.get_by_title(&original.title).await.unwrap().unwrap();
        assert_eq!(saved.inner, original);

        let mut fresh = indexed();
        fresh.title_translate.insert(Language::En, vec!["Reborn".into()]);
        fresh.begin = Some("2026-03-01T00:00:00Z".parse().unwrap());
        fresh.end = Some("2026-05-01T00:00:00Z".parse().unwrap());
        store.upsert(fresh).await.unwrap();

        let refreshed = store.get_by_oid(saved.id).await.unwrap().unwrap();
        assert_eq!(refreshed.inner.subscription, original.subscription);
        assert_eq!(refreshed.inner.season_override, original.season_override);
        let search = Search::new(store.get.clone(), db.collection("entry"), db.collection("alias"));
        let hits = search.suggestions("reborn").await.unwrap().metadata.unwrap();
        assert_eq!(hits.items[0].meta, refreshed);
        let spring = store
            .get_by_season(YearSeason::new(2026, Season::Spring))
            .await
            .unwrap();
        assert_eq!(spring, [refreshed]);
        db.drop().await.unwrap();
    }
}
