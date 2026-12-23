// Body of the web hooks to identity-svc (compose.yaml, aret-backend#12): the account id
// (nil while registering, before the account is saved) and its public username. Never the email:
// identity-svc receives no contact data.
function(ctx) {
  identity_id: ctx.identity.id,
  username: if std.objectHas(ctx.identity.traits, 'username') then ctx.identity.traits.username else null,
}
