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

  function selectedPoolConfig() {
    var activeRadio = document.querySelector('input[name="pool"]:checked');
    if (activeRadio) {
      return {
        unit: Number(activeRadio.dataset.unitCents || 20),
        max: Math.max(1, Number(activeRadio.dataset.maxStock || 1)),
        stock: Number(activeRadio.dataset.stock || 0)
      };
    }
    return {
      unit: Number((qtyInput && qtyInput.dataset.unitCents) || 20),
      max: Number((qtyInput && qtyInput.max) || 500),
      stock: Number((qtyInput && qtyInput.max) || 0)
    };
  }

  function updateTotal() {
    if (!qtyInput || !totalEl) return;
    var cfg = selectedPoolConfig();
    qtyInput.max = String(cfg.max);
    if (maxLabel) {
      maxLabel.textContent = 'Quantity (max ' + cfg.stock + ' in selected pool)';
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
      balBtn.disabled = bal < cents;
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
