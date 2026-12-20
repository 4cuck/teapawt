TIMERS := teapot-cache-check.timer teapot-cache-compact.timer teapot-cache-expire.timer
UNITS := teapot-cache-maintenance@.service $(TIMERS)

.PHONY: test install enable disable

test:
	/usr/bin/python3 -B -m unittest test_rebuild_page_store test_maintain_page_store
	/usr/bin/python3 -B test_maintain_page_store.py --isolated
	systemd-analyze verify $(UNITS)

install:
	install -D -o root -g root -m 0644 maintain_page_store.py $(DESTDIR)/usr/local/libexec/teapot-cache-maintenance
	install -d -m 0755 $(DESTDIR)/etc/systemd/system
	install -o root -g root -m 0644 $(UNITS) $(DESTDIR)/etc/systemd/system/

enable:
	systemctl daemon-reload
	systemctl enable --now $(TIMERS)

disable:
	systemctl disable --now $(TIMERS)
