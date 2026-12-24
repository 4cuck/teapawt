TIMERS := teapot-cache-check.timer teapot-cache-compact.timer teapot-cache-expire.timer teapot-backup.timer
HEALER := teapot-page-healer.service
UNITS := teapot-cache-maintenance@.service teapot-backup.service $(HEALER) $(TIMERS)

.PHONY: test install enable disable

test:
	bash -n backup.sh
	/usr/bin/python3 -B -m unittest test_rebuild_page_store test_maintain_page_store test_heal_page_cache test_fetch_android_query_ids
	/usr/bin/python3 -B test_maintain_page_store.py --isolated
	systemd-analyze verify $(UNITS)

install:
	install -D -o root -g root -m 0644 maintain_page_store.py $(DESTDIR)/usr/local/libexec/teapot-cache-maintenance
	install -D -o root -g root -m 0644 heal_page_cache.py $(DESTDIR)/usr/local/libexec/teapot-page-healer
	install -D -o root -g root -m 0644 backup.sh $(DESTDIR)/usr/local/libexec/teapot-backup
	install -d -m 0755 $(DESTDIR)/etc/systemd/system
	install -o root -g root -m 0644 $(UNITS) $(DESTDIR)/etc/systemd/system/

enable:
	systemctl daemon-reload
	systemctl enable --now $(TIMERS)
	systemctl enable $(HEALER)
	systemctl restart $(HEALER)

disable:
	systemctl disable --now $(TIMERS) $(HEALER)
