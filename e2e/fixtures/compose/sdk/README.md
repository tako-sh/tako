# Compose SDK fixture

`web` and `worker` are `sdk: true` services from one image; `redis` and `nginx`
are plain services. The E2E runner deploys the group and checks secrets,
channels published from the worker and received through the web route,
workflows enqueued by `web` and run by `worker`, a cron schedule, `tako.dataDir`
across deploys and a server restart, that a secret rotation replaces only the
SDK services, and rollback.

The full client creates the channel replay database on Ubuntu. Both deployments
select it with `[envs.production.channels].db`. Workflow runs use their own
stream on the network broker, shared by both servers.
