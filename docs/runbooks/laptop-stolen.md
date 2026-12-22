# Laptop stolen while travelling

**At risk:** ingests that exist only on the laptop and its travel SSD (level `TravelSafe`
needs both; with the laptop gone, the SSD copy is the only one). The cards, if not yet
formatted, are the other copy.

1. Keep every card from the trip. Do not format.
2. Revoke the laptop's client certificate: add its serial (`openssl x509 -serial -noout -in
   laptop.pem`) to the file named by `tls.revoked_file` (takes effect on the next request, no
   restart; or to `tls.revoked` in the server config and restart), so a thief cannot add data. Agents can only add, never delete
   (Invariant 10), so the archive itself is not at risk.
3. The travel SSD is encrypted (gocryptfs); if it was stolen too, the data is unreadable
   without the passphrase. If it is still with you: on a new or borrowed machine with the
   agent, `tapelib-agent sync` from the SSD's vault sends everything home (manifests first).
4. Re-ingest the cards that are still at hand on the new laptop: already-synced contents are
   recognized, the rest is added.
5. Issue a new agent certificate for the replacement laptop.

**Done when:** every card from the trip shows `SafeToFormat` in the agent's report.
