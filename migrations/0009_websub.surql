-- WebSub subscriptions: push instead of polling.
--
-- Polling puts a floor under latency that no amount of tuning removes. An
-- `@hourly` feed is thirty minutes stale on average, and the only way to find
-- out sooner is to ask more often — which is both rude and, across two thousand
-- sites, expensive.
--
-- WebSub inverts it. A feed that declares `<link rel="hub">` can be subscribed
-- to, and the hub POSTs us within seconds of publication. Latency goes from
-- ~30 minutes to ~2 seconds, and request volume goes DOWN, because a subscribed
-- feed stops being polled at all.

DEFINE TABLE IF NOT EXISTS subscription SCHEMAFULL;

DEFINE FIELD IF NOT EXISTS uri   ON subscription TYPE record<uri>;
-- Where we subscribe. Taken from the feed's own `rel="hub"` declaration.
DEFINE FIELD IF NOT EXISTS hub   ON subscription TYPE string ASSERT $value != "";
-- What we subscribe TO — the feed's canonical `rel="self"`, which is not always
-- the URL we happen to fetch it from. A hub matches on the topic it published,
-- so using our own URL here means the subscription is accepted and then never
-- delivers.
DEFINE FIELD IF NOT EXISTS topic ON subscription TYPE string ASSERT $value != "";

-- Shared with the hub at subscribe time; every delivery carries an
-- `X-Hub-Signature` HMAC over the body, keyed with this.
--
-- NEVER LOG THIS. It is the only thing distinguishing a real delivery from
-- anyone who has learned the callback URL, and callback URLs travel through
-- other people's systems.
DEFINE FIELD IF NOT EXISTS secret ON subscription TYPE string;

-- pending  — subscribe sent, hub has not verified yet
-- active   — verified, deliveries expected
-- failed   — the hub refused, or verification never arrived
-- disabled — we unsubscribed, or the feed stopped advertising a hub
DEFINE FIELD IF NOT EXISTS state ON subscription TYPE string DEFAULT "pending"
    ASSERT $value IN ["pending", "active", "failed", "disabled"];

-- Subscriptions expire. A hub grants a lease measured in seconds and stops
-- delivering when it lapses, silently — so this is polled and renewed ahead of
-- time. A subscription that is not renewed does not fail loudly; it just goes
-- quiet, which is the worst failure mode available and the reason this column
-- is indexed.
DEFINE FIELD IF NOT EXISTS lease_expires_at ON subscription TYPE option<datetime>;

DEFINE FIELD IF NOT EXISTS last_delivery_at ON subscription TYPE option<datetime>;
DEFINE FIELD IF NOT EXISTS deliveries       ON subscription TYPE int DEFAULT 0;
DEFINE FIELD IF NOT EXISTS last_error       ON subscription TYPE option<string>;
DEFINE FIELD IF NOT EXISTS created_at       ON subscription TYPE datetime DEFAULT time::now();

-- One subscription per URI. Two would mean two callbacks for one feed and
-- double the fetches for every publication.
DEFINE INDEX IF NOT EXISTS subscription_uri   ON subscription FIELDS uri UNIQUE;
DEFINE INDEX IF NOT EXISTS subscription_lease ON subscription FIELDS lease_expires_at;
DEFINE INDEX IF NOT EXISTS subscription_state ON subscription FIELDS state;
