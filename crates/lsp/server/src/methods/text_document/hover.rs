use rg_lsp_proto::{HoverNavigation, HoverResult};
use tower_lsp_server::{gen_lsp_types::*, jsonrpc::Result};

use crate::methods::DocumentMethodContext;

#[tracing::instrument(
    level = "trace", skip_all,
    fields(
        rg.position = ?params.text_document_position_params.position
    )
)]
pub(crate) async fn hover(
    ctx: DocumentMethodContext,
    params: HoverParams,
    navigation: HoverNavigation,
) -> Result<Option<HoverResult>> {
    let position = params.text_document_position_params.position;
    let input = ctx.position(position)?;
    tracing::trace!("hover request received");
    let result = ctx
        .engine_client
        .query("hover", move |engine_client, request_context| async move {
            engine_client
                .hover(request_context, input, navigation)
                .await
        })
        .await;
    let hover = ctx.finish_semantic_query(result)?;
    tracing::trace!(has_hover = hover.is_some(), "hover request answered");

    Ok(hover)
}
