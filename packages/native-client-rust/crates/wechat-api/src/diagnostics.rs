use super::*;

pub(crate) fn routes() -> Router<App> {
    Router::new().api_route("/v1/accounts/{a}/diagnostics", get(diagnostics))
}

async fn diagnostics(
    State(app): State<App>,
    Extension(c): Extension<Claims>,
    Path(a): Path<String>,
) -> ApiResult<Json<wechat_core::NativeDiagnosticSummary>> {
    c.require(Some(&a), "read")?;
    Ok(Json(app.core.diagnostic_summary(&a)?))
}
