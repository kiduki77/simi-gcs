use simi_http::{AssistantClass, Audit, Auth, RouteSpec, Routes};

#[utoipa::path(get, path = "/things")]
async fn list_things() -> &'static str {
    "[]"
}

async fn delete_things() {}

fn main() {
    let (schemas, paths, router) = utoipa_axum::routes!(list_things);
    let _ = Routes::<()>::new().route(
        (schemas, paths, router.delete(delete_things)),
        RouteSpec {
            auth: Auth::Public,
            audit: Audit::NotAudited("read only"),
            assistant: AssistantClass::Read,
        },
    );
}
