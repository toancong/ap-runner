use laravel::db::Transaction;

pub async fn migrate(tx: &mut Transaction<'_>) -> laravel::Result<()> {
    let config = laravel::config().section::<crate::AiConfig>().conversations.clone();

    tx.schema()
        .create(&config.conversations_table, |table| {
            table.string("id").length(36).primary();
            table.string("participant_type").nullable();
            table.big_integer("participant_id").unsigned().nullable();
            table.string("title");
            table.timestamps();
            table
                .index(["participant_type", "participant_id", "updated_at"])
                .name("participant_updated_at_index");
        })
        .await?;

    tx.schema()
        .create(&config.messages_table, |table| {
            table.string("id").length(36).primary();
            table.string("conversation_id").length(36).index();
            table.string("participant_type").nullable();
            table.big_integer("participant_id").unsigned().nullable();
            table.string("agent");
            table.string("role").length(25);
            table.text("content");
            table.text("attachments");
            table.long_text("steps");
            table.text("usage");
            table.text("meta");
            table.string("status").length(25);
            table.timestamps();
            table
                .index(["conversation_id", "participant_type", "participant_id", "updated_at"])
                .name("conversation_index");
            table
                .index(["participant_type", "participant_id", "agent"])
                .name("participant_index");
        })
        .await
}
