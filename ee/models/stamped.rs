//! The overlay's tables share the stamped insert of `crate::models::stamped`.

/// Inserts `active`, stamped like any other insert, or on a conflict with `keys` overwrites `update`.
pub(crate) async fn upsert<A>(
    conn: &impl sea_orm::ConnectionTrait,
    active: A,
    keys: impl IntoIterator<Item = <A::Entity as sea_orm::EntityTrait>::Column>,
    update: impl IntoIterator<Item = <A::Entity as sea_orm::EntityTrait>::Column>,
) -> Result<(), crate::error::YorishiroError>
where
    A: sea_orm::ActiveModelTrait + sea_orm::ActiveModelBehavior + Send,
{
    use crate::error::ResultExt;
    let active = A::before_save(active, conn, true).await.internal()?;
    <A::Entity as sea_orm::EntityTrait>::insert(active)
        .on_conflict(
            sea_orm::sea_query::OnConflict::columns(keys)
                .update_columns(update)
                .to_owned(),
        )
        .exec(conn)
        .await
        .internal()?;
    Ok(())
}
