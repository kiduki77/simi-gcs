use simi_http::{AssistantClass, Audit, Auth, EventKind, Role, RouteSpec};

fn main() {
    let _no_audit = RouteSpec {
        auth: Auth::Session(Role::Operator),
        assistant: AssistantClass::Read,
    };
    let _no_assistant = RouteSpec {
        auth: Auth::Session(Role::Admin),
        audit: Audit::Audited(EventKind::setting("ops.link.add")),
    };
    let _no_auth = RouteSpec {
        audit: Audit::NotAudited("read only"),
        assistant: AssistantClass::Forbidden,
    };
}
