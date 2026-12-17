//! Reads a Postal installation straight from its MariaDB/MySQL database.
//!
//! Postal keeps all of its configuration (servers, domains with their DKIM
//! private keys, credentials, HTTP endpoints, webhooks, routes and IP pools)
//! in one `postal` database. There is no export API that covers this, so the
//! migration reads the tables directly. Only configuration is read; message
//! history lives in separate per-server databases and is not migrated.
//!
//! Every integer column is cast to `SIGNED` so a single `i64` reader works
//! regardless of the underlying `INT`/`BIGINT`/`TINYINT` width, and booleans
//! come back as 0/1.

use std::collections::HashMap;

use anyhow::{Context, Result};
use sqlx::mysql::MySqlPoolOptions;
use sqlx::{MySql, Pool, Row};

pub struct Postal {
    pool: Pool<MySql>,
}

#[derive(Debug, Clone)]
pub struct Org {
    pub id: i64,
    pub name: String,
    pub permalink: String,
}

#[derive(Debug, Clone)]
pub struct Server {
    pub id: i64,
    pub org_id: i64,
    pub name: String,
    pub permalink: String,
    pub mode: String,
}

/// Who owns a Postal domain. Postal attaches a domain either to one server or
/// to a whole organization, where every server of that organization may send
/// from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainOwner {
    Server(i64),
    Organization(i64),
    /// The row names no owner this tool can place; `owner_type` as stored.
    Unknown(String),
}

#[derive(Debug, Clone)]
pub struct Domain {
    pub owner: DomainOwner,
    pub name: String,
    pub dkim_private_key: Option<String>,
    pub verified: bool,
}

#[derive(Debug, Clone)]
pub struct Credential {
    pub server_id: i64,
    pub name: String,
    /// Postal credential type: `SMTP` or `API`.
    pub kind: String,
    pub key: String,
}

#[derive(Debug, Clone)]
pub struct Webhook {
    pub server_id: i64,
    pub name: String,
    pub url: String,
    pub all_events: bool,
    pub sign: bool,
    pub enabled: bool,
    pub events: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct Route {
    pub server_id: i64,
    pub name: String,
    pub domain: Option<String>,
    /// Postal route mode: `Endpoint`, `Accept`, `Hold`, `Bounce`, `Reject`.
    pub mode: String,
    pub endpoint_type: Option<String>,
    pub endpoint_id: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct IpPool {
    pub id: i64,
    pub name: String,
    pub default: bool,
}

#[derive(Debug, Clone)]
pub struct IpAddress {
    pub pool_id: i64,
    pub ipv4: Option<String>,
    pub ipv6: Option<String>,
    pub hostname: Option<String>,
}

/// Everything read from a Postal database, ready to map onto CamelMailer.
pub struct Snapshot {
    pub orgs: Vec<Org>,
    pub servers: Vec<Server>,
    pub domains: Vec<Domain>,
    pub credentials: Vec<Credential>,
    pub webhooks: Vec<Webhook>,
    pub routes: Vec<Route>,
    /// HTTP endpoint id -> URL, so a route to an endpoint resolves to its URL.
    pub http_endpoints: HashMap<i64, String>,
    pub ip_pools: Vec<IpPool>,
    pub ip_addresses: Vec<IpAddress>,
}

impl Postal {
    pub async fn connect(url: &str) -> Result<Self> {
        let pool = MySqlPoolOptions::new()
            .max_connections(4)
            .connect(url)
            .await
            .context("connecting to the Postal database")?;
        Ok(Self { pool })
    }

    pub async fn read(&self) -> Result<Snapshot> {
        let orgs = self.orgs().await?;
        let servers = self.servers().await?;
        let domains = self.domains().await?;
        let credentials = self.credentials().await?;
        let webhooks = self.webhooks().await?;
        let routes = self.routes().await?;
        let http_endpoints = self.http_endpoints().await?;
        let ip_pools = self.ip_pools().await?;
        let ip_addresses = self.ip_addresses().await?;
        Ok(Snapshot {
            orgs,
            servers,
            domains,
            credentials,
            webhooks,
            routes,
            http_endpoints,
            ip_pools,
            ip_addresses,
        })
    }

    async fn orgs(&self) -> Result<Vec<Org>> {
        let rows = sqlx::query(
            "SELECT CAST(id AS SIGNED) AS id, name, permalink \
             FROM organizations WHERE deleted_at IS NULL",
        )
        .fetch_all(&self.pool)
        .await
        .context("reading organizations")?;
        Ok(rows
            .into_iter()
            .map(|r| Org {
                id: r.get::<i64, _>("id"),
                name: r.get::<Option<String>, _>("name").unwrap_or_default(),
                permalink: r.get::<Option<String>, _>("permalink").unwrap_or_default(),
            })
            .collect())
    }

    async fn servers(&self) -> Result<Vec<Server>> {
        let rows = sqlx::query(
            "SELECT CAST(id AS SIGNED) AS id, \
                    CAST(organization_id AS SIGNED) AS org_id, \
                    name, permalink, mode \
             FROM servers WHERE deleted_at IS NULL",
        )
        .fetch_all(&self.pool)
        .await
        .context("reading servers")?;
        Ok(rows
            .into_iter()
            .map(|r| Server {
                id: r.get::<i64, _>("id"),
                org_id: r.get::<Option<i64>, _>("org_id").unwrap_or_default(),
                name: r.get::<Option<String>, _>("name").unwrap_or_default(),
                permalink: r.get::<Option<String>, _>("permalink").unwrap_or_default(),
                mode: r.get::<Option<String>, _>("mode").unwrap_or_default(),
            })
            .collect())
    }

    async fn domains(&self) -> Result<Vec<Domain>> {
        // A Postal domain belongs to a server directly (server_id) or through
        // the polymorphic owner (owner_type 'Server' or 'Organization').
        let rows = sqlx::query(
            "SELECT name, dkim_private_key, owner_type, \
                    CAST(owner_id AS SIGNED) AS owner_id, \
                    CAST(server_id AS SIGNED) AS server_id, \
                    CAST(verified_at IS NOT NULL AS SIGNED) AS verified \
             FROM domains",
        )
        .fetch_all(&self.pool)
        .await
        .context("reading domains")?;
        Ok(rows
            .into_iter()
            .map(|r| {
                let owner_type = r.get::<Option<String>, _>("owner_type").unwrap_or_default();
                Domain {
                    owner: resolve_owner(
                        &owner_type,
                        r.get::<Option<i64>, _>("owner_id"),
                        r.get::<Option<i64>, _>("server_id"),
                    ),
                    name: r.get::<Option<String>, _>("name").unwrap_or_default(),
                    dkim_private_key: r.get::<Option<String>, _>("dkim_private_key"),
                    verified: r.get::<i64, _>("verified") != 0,
                }
            })
            .collect())
    }

    async fn credentials(&self) -> Result<Vec<Credential>> {
        let rows = sqlx::query(
            "SELECT CAST(server_id AS SIGNED) AS server_id, name, `type` AS kind, `key` \
             FROM credentials",
        )
        .fetch_all(&self.pool)
        .await
        .context("reading credentials")?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let key = r.get::<Option<String>, _>("key").unwrap_or_default();
                let server_id = r.get::<Option<i64>, _>("server_id")?;
                if key.is_empty() {
                    return None;
                }
                Some(Credential {
                    server_id,
                    name: r.get::<Option<String>, _>("name").unwrap_or_default(),
                    kind: r.get::<Option<String>, _>("kind").unwrap_or_default(),
                    key,
                })
            })
            .collect())
    }

    async fn webhooks(&self) -> Result<Vec<Webhook>> {
        let events_rows = sqlx::query(
            "SELECT CAST(webhook_id AS SIGNED) AS webhook_id, event FROM webhook_events",
        )
        .fetch_all(&self.pool)
        .await
        .context("reading webhook events")?;
        let mut by_webhook: HashMap<i64, Vec<String>> = HashMap::new();
        for r in events_rows {
            if let (Some(id), Some(event)) = (
                r.get::<Option<i64>, _>("webhook_id"),
                r.get::<Option<String>, _>("event"),
            ) {
                by_webhook.entry(id).or_default().push(event);
            }
        }

        let rows = sqlx::query(
            "SELECT CAST(id AS SIGNED) AS id, CAST(server_id AS SIGNED) AS server_id, \
                    name, url, \
                    CAST(all_events AS SIGNED) AS all_events, \
                    CAST(enabled AS SIGNED) AS enabled, \
                    CAST(sign AS SIGNED) AS sign_ \
             FROM webhooks",
        )
        .fetch_all(&self.pool)
        .await
        .context("reading webhooks")?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let id = r.get::<i64, _>("id");
                let url = r.get::<Option<String>, _>("url").unwrap_or_default();
                let server_id = r.get::<Option<i64>, _>("server_id")?;
                if url.is_empty() {
                    return None;
                }
                Some(Webhook {
                    server_id,
                    name: r.get::<Option<String>, _>("name").unwrap_or_default(),
                    url,
                    all_events: r.get::<i64, _>("all_events") != 0,
                    sign: r.get::<i64, _>("sign_") != 0,
                    enabled: r.get::<i64, _>("enabled") != 0,
                    events: by_webhook.remove(&id).unwrap_or_default(),
                })
            })
            .collect())
    }

    async fn routes(&self) -> Result<Vec<Route>> {
        // Join the route's domain name in directly so we do not need a second
        // lookup table. domain_id may be null for catch-all routes.
        let rows = sqlx::query(
            "SELECT CAST(r.server_id AS SIGNED) AS server_id, r.name, d.name AS domain, \
                    r.mode, r.endpoint_type, CAST(r.endpoint_id AS SIGNED) AS endpoint_id \
             FROM routes r LEFT JOIN domains d ON d.id = r.domain_id",
        )
        .fetch_all(&self.pool)
        .await
        .context("reading routes")?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let server_id = r.get::<Option<i64>, _>("server_id")?;
                Some(Route {
                    server_id,
                    name: r.get::<Option<String>, _>("name").unwrap_or_default(),
                    domain: r.get::<Option<String>, _>("domain"),
                    mode: r.get::<Option<String>, _>("mode").unwrap_or_default(),
                    endpoint_type: r.get::<Option<String>, _>("endpoint_type"),
                    endpoint_id: r.get::<Option<i64>, _>("endpoint_id"),
                })
            })
            .collect())
    }

    async fn http_endpoints(&self) -> Result<HashMap<i64, String>> {
        let rows = sqlx::query("SELECT CAST(id AS SIGNED) AS id, url FROM http_endpoints")
            .fetch_all(&self.pool)
            .await
            .context("reading HTTP endpoints")?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let url = r.get::<Option<String>, _>("url").unwrap_or_default();
                if url.is_empty() {
                    return None;
                }
                Some((r.get::<i64, _>("id"), url))
            })
            .collect())
    }

    async fn ip_pools(&self) -> Result<Vec<IpPool>> {
        let rows = sqlx::query(
            "SELECT CAST(id AS SIGNED) AS id, name, CAST(`default` AS SIGNED) AS is_default \
             FROM ip_pools",
        )
        .fetch_all(&self.pool)
        .await
        .context("reading IP pools")?;
        Ok(rows
            .into_iter()
            .map(|r| IpPool {
                id: r.get::<i64, _>("id"),
                name: r.get::<Option<String>, _>("name").unwrap_or_default(),
                default: r.get::<i64, _>("is_default") != 0,
            })
            .collect())
    }

    async fn ip_addresses(&self) -> Result<Vec<IpAddress>> {
        let rows = sqlx::query(
            "SELECT CAST(ip_pool_id AS SIGNED) AS pool_id, ipv4, ipv6, hostname FROM ip_addresses",
        )
        .fetch_all(&self.pool)
        .await
        .context("reading IP addresses")?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let pool_id = r.get::<Option<i64>, _>("pool_id")?;
                Some(IpAddress {
                    pool_id,
                    ipv4: r.get::<Option<String>, _>("ipv4"),
                    ipv6: r.get::<Option<String>, _>("ipv6"),
                    hostname: r.get::<Option<String>, _>("hostname"),
                })
            })
            .collect())
    }
}

/// Decide who owns a Postal `domains` row from its polymorphic owner columns
/// and the older `server_id` column.
pub fn resolve_owner(
    owner_type: &str,
    owner_id: Option<i64>,
    server_id: Option<i64>,
) -> DomainOwner {
    match owner_type {
        "Server" => owner_id
            .or(server_id)
            .map(DomainOwner::Server)
            .unwrap_or_else(|| DomainOwner::Unknown("server owner without an id".into())),
        "Organization" => owner_id
            .map(DomainOwner::Organization)
            .unwrap_or_else(|| DomainOwner::Unknown("organization owner without an id".into())),
        "" => server_id
            .map(DomainOwner::Server)
            .unwrap_or_else(|| DomainOwner::Unknown("no owner".into())),
        other => DomainOwner::Unknown(format!("owner type {other:?}")),
    }
}

/// Where each Postal domain goes in Camelmailer.
///
/// Camelmailer attaches every domain to one server. A Postal server-owned
/// domain goes to its server. A Postal organization-owned domain is created
/// on each of that organization's servers, with the same DKIM key.
#[derive(Debug, Default)]
pub struct DomainPlan<'a> {
    /// Postal server id -> the domains to create on it. Its own domains come
    /// first, then the organization-wide ones.
    pub per_server: HashMap<i64, Vec<&'a Domain>>,
    /// Postal server id -> organization-wide domains left off that server
    /// because the server has its own domain with the same name. Postal gives
    /// the server's own domain precedence too.
    pub shadowed: HashMap<i64, Vec<&'a Domain>>,
    /// Domains that cannot be placed on any server, with the reason.
    pub not_migrated: Vec<(&'a Domain, String)>,
    /// Number of organization-owned domains found.
    pub org_wide: usize,
}

impl DomainPlan<'_> {
    /// How many domains will be created across all servers.
    pub fn creates(&self) -> usize {
        self.per_server.values().map(Vec::len).sum()
    }
}

pub fn plan_domains<'a>(orgs: &[Org], servers: &[Server], domains: &'a [Domain]) -> DomainPlan<'a> {
    let mut plan = DomainPlan::default();
    let known_server = |id: i64| servers.iter().any(|s| s.id == id);

    // Server-owned first, so the shadowing check below sees them all.
    for d in domains {
        if d.name.is_empty() {
            plan.not_migrated.push((d, "the domain has no name".into()));
            continue;
        }
        match &d.owner {
            DomainOwner::Server(id) if known_server(*id) => {
                plan.per_server.entry(*id).or_default().push(d);
            }
            DomainOwner::Server(id) => plan
                .not_migrated
                .push((d, format!("its Postal server (id {id}) no longer exists"))),
            DomainOwner::Organization(_) => {}
            DomainOwner::Unknown(why) => plan
                .not_migrated
                .push((d, format!("it has an unsupported owner ({why})"))),
        }
    }

    for d in domains {
        let DomainOwner::Organization(org_id) = d.owner else {
            continue;
        };
        if d.name.is_empty() {
            continue;
        }
        plan.org_wide += 1;
        let org_servers: Vec<&Server> = servers.iter().filter(|s| s.org_id == org_id).collect();
        if org_servers.is_empty() {
            let reason = match orgs.iter().find(|o| o.id == org_id) {
                Some(org) => format!(
                    "organization-wide domain, and organization {:?} has no servers to create it on",
                    org.name
                ),
                None => format!(
                    "organization-wide domain, and its Postal organization (id {org_id}) no longer exists"
                ),
            };
            plan.not_migrated.push((d, reason));
            continue;
        }
        for s in org_servers {
            let own = plan.per_server.entry(s.id).or_default();
            let clash = own.iter().any(|o| {
                matches!(o.owner, DomainOwner::Server(_)) && o.name.eq_ignore_ascii_case(&d.name)
            });
            if clash {
                plan.shadowed.entry(s.id).or_default().push(d);
            } else {
                own.push(d);
            }
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    fn org(id: i64, name: &str) -> Org {
        Org {
            id,
            name: name.into(),
            permalink: name.to_lowercase(),
        }
    }

    fn server(id: i64, org_id: i64) -> Server {
        Server {
            id,
            org_id,
            name: format!("Server {id}"),
            permalink: format!("server-{id}"),
            mode: "Live".into(),
        }
    }

    fn domain(owner: DomainOwner, name: &str) -> Domain {
        Domain {
            owner,
            name: name.into(),
            dkim_private_key: Some("KEY".into()),
            verified: true,
        }
    }

    fn names(plan: &DomainPlan, server_id: i64) -> Vec<String> {
        plan.per_server
            .get(&server_id)
            .map(|v| v.iter().map(|d| d.name.clone()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn resolves_server_owner() {
        assert_eq!(
            resolve_owner("Server", Some(7), None),
            DomainOwner::Server(7)
        );
        // owner_id wins over the older server_id column.
        assert_eq!(
            resolve_owner("Server", Some(7), Some(3)),
            DomainOwner::Server(7)
        );
        assert_eq!(
            resolve_owner("Server", None, Some(3)),
            DomainOwner::Server(3)
        );
    }

    #[test]
    fn resolves_legacy_rows_by_server_id() {
        assert_eq!(resolve_owner("", None, Some(3)), DomainOwner::Server(3));
        assert!(matches!(
            resolve_owner("", None, None),
            DomainOwner::Unknown(_)
        ));
    }

    #[test]
    fn resolves_organization_owner() {
        assert_eq!(
            resolve_owner("Organization", Some(2), None),
            DomainOwner::Organization(2)
        );
        // server_id is not an organization id.
        assert!(matches!(
            resolve_owner("Organization", None, Some(3)),
            DomainOwner::Unknown(_)
        ));
    }

    #[test]
    fn unknown_owner_type_is_kept_for_reporting() {
        assert_eq!(
            resolve_owner("User", Some(1), None),
            DomainOwner::Unknown("owner type \"User\"".into())
        );
    }

    #[test]
    fn organization_domain_goes_on_every_server_of_its_org() {
        let orgs = [org(1, "Acme"), org(2, "Other")];
        let servers = [server(10, 1), server(11, 1), server(20, 2)];
        let domains = [
            domain(DomainOwner::Server(10), "own.example"),
            domain(DomainOwner::Organization(1), "acme.example"),
        ];
        let plan = plan_domains(&orgs, &servers, &domains);
        assert_eq!(names(&plan, 10), ["own.example", "acme.example"]);
        assert_eq!(names(&plan, 11), ["acme.example"]);
        assert!(names(&plan, 20).is_empty());
        assert_eq!(plan.org_wide, 1);
        assert_eq!(plan.creates(), 3);
        assert!(plan.not_migrated.is_empty());
        // The DKIM key travels with every copy.
        assert!(plan.per_server[&11][0].dkim_private_key.is_some());
    }

    #[test]
    fn organization_without_servers_is_reported() {
        let orgs = [org(1, "Acme"), org(2, "Empty")];
        let servers = [server(10, 1)];
        let domains = [
            domain(DomainOwner::Organization(2), "empty.example"),
            domain(DomainOwner::Organization(9), "gone.example"),
        ];
        let plan = plan_domains(&orgs, &servers, &domains);
        assert_eq!(plan.creates(), 0);
        assert_eq!(plan.not_migrated.len(), 2);
        assert!(plan.not_migrated[0].1.contains("\"Empty\" has no servers"));
        assert!(plan.not_migrated[1].1.contains("no longer exists"));
    }

    #[test]
    fn server_domain_takes_precedence_over_org_domain_of_same_name() {
        let orgs = [org(1, "Acme")];
        let servers = [server(10, 1), server(11, 1)];
        let domains = [
            domain(DomainOwner::Organization(1), "shared.example"),
            domain(DomainOwner::Server(10), "Shared.example"),
        ];
        let plan = plan_domains(&orgs, &servers, &domains);
        assert_eq!(names(&plan, 10), ["Shared.example"]);
        assert_eq!(names(&plan, 11), ["shared.example"]);
        assert_eq!(plan.shadowed[&10].len(), 1);
    }

    #[test]
    fn unplaceable_domains_are_reported() {
        let orgs = [org(1, "Acme")];
        let servers = [server(10, 1)];
        let domains = [
            domain(DomainOwner::Server(99), "deleted-server.example"),
            domain(DomainOwner::Unknown("no owner".into()), "orphan.example"),
            domain(DomainOwner::Server(10), ""),
        ];
        let plan = plan_domains(&orgs, &servers, &domains);
        assert_eq!(plan.creates(), 0);
        let reasons: Vec<&str> = plan.not_migrated.iter().map(|(_, r)| r.as_str()).collect();
        assert_eq!(reasons.len(), 3);
        assert!(reasons[0].contains("id 99"));
        assert!(reasons[1].contains("unsupported owner (no owner)"));
        assert!(reasons[2].contains("no name"));
    }
}
