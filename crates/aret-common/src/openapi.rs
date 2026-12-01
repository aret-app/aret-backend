//! OpenAPI pieces shared by the services (spec §6.3, aret-backend#5).

use utoipa::Modify;
use utoipa::openapi::OpenApi;
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};

/// Adds the `bearer` security scheme: a short-lived Kratos session JWT
/// (`/kratos/sessions/whoami?tokenize_as=aret`), sent as `Authorization: Bearer <token>`.
#[derive(Debug, Clone, Copy, Default)]
pub struct BearerAuth;

impl Modify for BearerAuth {
    fn modify(&self, openapi: &mut OpenApi) {
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "bearer",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .bearer_format("JWT")
                    .description(Some(
                        "Kratos session JWT from /kratos/sessions/whoami?tokenize_as=aret",
                    ))
                    .build(),
            ),
        );
    }
}
