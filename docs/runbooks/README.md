# Runbooks

One page per incident. Each starts with what is at risk, then the steps in order, then how to
know it is over. Commands assume the server config at `/etc/tapelib/server.toml`; stop the
server (`systemctl stop tapelib-server`) before any command marked *(server stopped)*.

| Incident | Page |
|---|---|
| NAS (home archive) lost | [nas-lost.md](nas-lost.md) |
| Replica lost | [replica-lost.md](replica-lost.md) |
| Catalog corrupt | [catalog-corrupt.md](catalog-corrupt.md) |
| Laptop stolen while travelling | [laptop-stolen.md](laptop-stolen.md) |
| Card reported bad | [card-bad.md](card-bad.md) |
| Fixity failure | [fixity-failure.md](fixity-failure.md) |

Rules that hold in every incident:
- Never format a card or delete a source because of an incident. Protection levels only go
  up from verified copies; when in doubt, keep the card.
- Never edit files under `originals/` by hand. Repairs go through `tapelib repair`, which
  checks the good copy's hash first and journals the result.
- The journal is the truth; the catalog can always be rebuilt from it.
