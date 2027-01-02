(function () {
  function fmtUsd(cents) {
    var v = Math.max(0, Math.round(Number(cents) || 0));
    var d = Math.floor(v / 100);
    var r = v % 100;
    return '$' + d + '.' + (r < 10 ? '0' : '') + r;
  }

  var qtyInput = document.getElementById('shop-qty');
  var totalEl = document.getElementById('shop-total');
  var cardHint = document.getElementById('shop-card-min-hint');
  var maxLabel = document.getElementById('shop-qty-max-label');
  var balBtn = document.getElementById('shop-balance-btn');
  var balTerms = document.getElementById('shop-balance-terms');
  var poolRadios = document.querySelectorAll('input[name="pool"]');
  var contactRadios = document.querySelectorAll('input[name="contact"]');
  var anyCountEl = document.getElementById('shop-contact-any-count');
  var emailCountEl = document.getElementById('shop-contact-email-count');
  var smsCountEl = document.getElementById('shop-contact-sms-count');

  function selectedPoolConfig() {
    var activeRadio = document.querySelector('input[name="pool"]:checked');
    var allStock = activeRadio ? Number(activeRadio.dataset.stock || 0) : Number((qtyInput && qtyInput.max) || 0);
    var emailStock = activeRadio ? Number(activeRadio.dataset.emailStock || 0) : allStock;
    var smsStock = activeRadio ? Number(activeRadio.dataset.smsStock || 0) : 0;

    if (anyCountEl) anyCountEl.textContent = String(allStock);
    if (emailCountEl) emailCountEl.textContent = String(emailStock);
    if (smsCountEl) smsCountEl.textContent = String(smsStock);

    contactRadios.forEach(function (cr) {
      if (cr.value === 'email') cr.disabled = emailStock <= 0;
      else if (cr.value === 'sms') cr.disabled = smsStock <= 0;
      else cr.disabled = allStock <= 0;
    });

    var contactRadio = document.querySelector('input[name="contact"]:checked');
    if (contactRadio && contactRadio.disabled) {
      var anyRadio = document.querySelector('input[name="contact"][value="any"]');
      if (anyRadio) {
        anyRadio.checked = true;
        contactRadio = anyRadio;
      }
    }
    var contactKind = contactRadio ? contactRadio.value : 'any';
    var stock = contactKind === 'email' ? emailStock : contactKind === 'sms' ? smsStock : allStock;
    var maxCap = activeRadio ? Number(activeRadio.dataset.maxStock || 500) : 500;
    var max = Math.max(1, Math.min(maxCap, stock > 0 ? stock : 1));
    var unit = activeRadio
      ? Number(activeRadio.dataset.unitCents || 20)
      : Number((qtyInput && qtyInput.dataset.unitCents) || 20);

    return {
      unit: unit,
      max: max,
      stock: stock
    };
  }

  function updateTotal() {
    if (!qtyInput || !totalEl) return;
    var cfg = selectedPoolConfig();
    qtyInput.max = String(cfg.max);
    if (maxLabel) {
      maxLabel.textContent = 'Quantity (max ' + cfg.stock + ' matching filter)';
    }
    var min = Number(qtyInput.min || 1);
    var q = Math.floor(Number(qtyInput.value) || 1);
    if (q < min) q = min;
    if (q > cfg.max) {
      q = cfg.max;
      qtyInput.value = String(q);
    }
    var cents = q * cfg.unit;
    totalEl.textContent = fmtUsd(cents);
    if (cardHint) {
      cardHint.hidden = cents >= 200;
    }
    if (balBtn) {
      var bal = Number(balBtn.dataset.balanceCents || 0);
      balBtn.disabled = cfg.stock <= 0 || bal < cents;
      if (balTerms) {
        balTerms.textContent =
          bal >= cents
            ? 'Instant delivery from your balance (' + fmtUsd(cents) + ')'
            : 'Insufficient balance — need ' + fmtUsd(cents);
      }
    }
    document.querySelectorAll('.shop-preset-btn').forEach(function (btn) {
      var val = Number(btn.dataset.qty || 0);
      btn.classList.toggle('is-active', val === q);
    });
  }

  if (qtyInput) {
    qtyInput.addEventListener('input', updateTotal);
    qtyInput.addEventListener('change', updateTotal);
    poolRadios.forEach(function (r) {
      r.addEventListener('change', updateTotal);
    });
    contactRadios.forEach(function (r) {
      r.addEventListener('change', updateTotal);
    });
    document.querySelectorAll('.shop-preset-btn').forEach(function (btn) {
      btn.addEventListener('click', function () {
        var cfg = selectedPoolConfig();
        var val = Math.min(cfg.max, Math.max(1, Number(btn.dataset.qty || 1)));
        qtyInput.value = String(val);
        updateTotal();
      });
    });
    updateTotal();
  }

  var topupInput = document.getElementById('shop-topup-usd');
  if (topupInput) {
    document.querySelectorAll('.shop-topup-preset').forEach(function (btn) {
      btn.addEventListener('click', function () {
        topupInput.value = btn.dataset.usd || '5.00';
      });
    });
  }

  document.querySelectorAll('[data-copy-target]').forEach(function (btn) {
    btn.addEventListener('click', async function () {
      var sel = btn.getAttribute('data-copy-target');
      var el = sel ? document.getElementById(sel) : null;
      var text = el ? (el.value !== undefined ? el.value : el.textContent) : '';
      if (!text) return;
      var ok = false;
      if (navigator.clipboard && window.isSecureContext) {
        try {
          await navigator.clipboard.writeText(text);
          ok = true;
        } catch (_) {}
      }
      if (!ok) {
        try {
          var ta = document.createElement('textarea');
          ta.value = text;
          ta.style.position = 'fixed';
          ta.style.left = '-9999px';
          document.body.appendChild(ta);
          ta.select();
          ok = document.execCommand('copy');
          ta.remove();
        } catch (_) {}
      }
      var prev = btn.textContent;
      btn.textContent = ok ? 'Copied!' : 'Copy failed';
      setTimeout(function () {
        btn.textContent = prev;
      }, 1400);
    });
  });

  document.querySelectorAll('[data-copy-text]').forEach(function (btn) {
    btn.addEventListener('click', async function () {
      var text = btn.getAttribute('data-copy-text') || '';
      if (!text) return;
      var ok = false;
      if (navigator.clipboard && window.isSecureContext) {
        try {
          await navigator.clipboard.writeText(text);
          ok = true;
        } catch (_) {}
      }
      if (!ok) {
        try {
          var ta = document.createElement('textarea');
          ta.value = text;
          ta.style.position = 'fixed';
          ta.style.left = '-9999px';
          document.body.appendChild(ta);
          ta.select();
          ok = document.execCommand('copy');
          ta.remove();
        } catch (_) {}
      }
      var prev = btn.textContent;
      btn.textContent = ok ? 'Copied!' : 'Copy failed';
      setTimeout(function () {
        btn.textContent = prev;
      }, 1400);
    });
  });
})();
