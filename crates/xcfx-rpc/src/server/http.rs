use axum::{
  body::Bytes,
  extract::State,
  http::{StatusCode, header},
  response::{IntoResponse, Response},
};

use super::ServerContext;

pub(super) async fn handle(State(context): State<ServerContext>, body: Bytes) -> Response {
  let result = context.rpc.request(context.space, body.to_vec()).await;

  match result {
    Ok(Some(response)) => {
      let headers = [(header::CONTENT_TYPE, "application/json")];
      (headers, response).into_response()
    }
    Ok(None) => StatusCode::NO_CONTENT.into_response(),
    Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
  }
}
