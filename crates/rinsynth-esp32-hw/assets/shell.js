// Rust In Synth shared web shell — logo, tabs, SETTINGS + PRESETS wiring.
// A device page sets window.SHELL = { device, ap, subtitle, fw, presets:true }
// BEFORE loading this script, and provides the shell markup (topbar, tabbar,
// .page tabs). Device-specific JS stays in the page itself.

// ---- logo --------------------------------------------------------------
// Fetched and inlined so .logo-mark picks up the page's --toxic theme var.
fetch('/logo.svg').then(r => r.text()).then(svg => {
  const t = document.querySelector('.chrome-title');
  if (t) t.innerHTML = svg;
}).catch(() => {});

// ---- top-level tabs -----------------------------------------------------
document.querySelectorAll('.tabbar .tabs button').forEach(b => {
  b.addEventListener('click', () => {
    document.querySelectorAll('.tabbar .tabs button').forEach(x => x.classList.remove('active'));
    document.querySelectorAll('.page').forEach(x => x.classList.remove('active'));
    b.classList.add('active');
    document.getElementById('tab-' + b.dataset.tab).classList.add('active');
    if (b.dataset.tab === 'settings') refreshWifi();
    if (b.dataset.tab === 'presets' && window.SHELL && SHELL.presets) refreshPresets();
  });
});

// ---- SETTINGS sub-tabs --------------------------------------------------
const el = id => document.getElementById(id);
document.querySelectorAll('#settings-subtabs button').forEach(b => {
  b.addEventListener('click', () => {
    document.querySelectorAll('#settings-subtabs button').forEach(x => x.classList.remove('active'));
    b.classList.add('active');
    document.querySelectorAll('#tab-settings .subpage').forEach(x => x.style.display = 'none');
    el('sub-' + b.dataset.sub).style.display = '';
    if (b.dataset.sub === 'net') refreshWifi();
    if (b.dataset.sub === 'fw') otaStatus();
  });
});

function refreshWifi() {
  fetch('/wifi').then(r => r.json()).then(w => {
    if (el('w-ssid')) el('w-ssid').value = w.ssid || '';
    if (w.usb && el('usb-role')) el('usb-role').value = w.usb;
    const st = el('w-status');
    if (!st) return;
    if (w.ssid && w.ip && w.ip !== '0.0.0.0') {
      st.textContent = `Connected to '${w.ssid}' → http://${w.ip} · http://rustinsynth.local`;
      st.style.color = 'var(--toxic)';
    } else if (w.ssid) {
      st.textContent = `Connecting to '${w.ssid}'... (click Refresh IP in a few seconds)`;
      st.style.color = 'var(--gold)';
    } else {
      st.textContent = 'Not configured (SoftAP-only)';
      st.style.color = 'var(--chrome)';
    }
  }).catch(() => {});
}
if (el('w-save')) el('w-save').onclick = () => {
  const ssid = encodeURIComponent(el('w-ssid').value.trim());
  const pass = encodeURIComponent(el('w-pass').value);
  el('w-status').textContent = 'Connecting...';
  fetch(`/wifi?ssid=${ssid}&pass=${pass}`).then(r => r.json()).then(() => {
    setTimeout(refreshWifi, 3500);
  });
};
if (el('w-refresh')) el('w-refresh').onclick = refreshWifi;
if (el('usb-apply')) el('usb-apply').onclick = () => {
  const role = el('usb-role').value;
  if (!confirm(`Switch USB role to ${role.toUpperCase()}? The device will reboot.`)) return;
  fetch(`/cmd?k=usb&v=${role}`).then(() => {
    el('w-status').textContent = 'Rebooting into USB ' + role.toUpperCase() + ' mode...';
    setTimeout(refreshWifi, 5000);
  });
};

// ---- OTA firmware update ------------------------------------------------
let otaPoll = null;
function otaStatus() {
  fetch('/ota/status').then(r => r.json()).then(s => {
    if (el('ota-slot')) el('ota-slot').textContent =
      `running ${s.running} → writes ${s.target !== '?' ? s.target : (s.running === 'ota_0' ? 'ota_1' : 'ota_0')}`;
    if (s.state === 'receiving' && s.total > 0) {
      el('ota-bar').style.width =
        Math.min(100, (s.received / s.total) * 100).toFixed(0) + '%';
      el('ota-msg').textContent =
        `Receiving… ${(s.received / 1024).toFixed(0)} / ${(s.total / 1024).toFixed(0)} KB → ${s.target}`;
    } else if (s.state === 'reboot-pending') {
      el('ota-bar').style.width = '100%';
      el('ota-msg').textContent = `Verified → ${s.target}. Reboot to apply.`;
      el('ota-reboot').style.display = '';
      clearInterval(otaPoll); otaPoll = null;
    } else if (s.state === 'failed') {
      el('ota-msg').textContent = 'Upload failed — audio is back, nothing was changed.';
      clearInterval(otaPoll); otaPoll = null;
    }
  }).catch(() => {});
}
if (el('ota-upload')) el('ota-upload').onclick = () => {
  const f = el('ota-file').files[0];
  if (!f) { el('ota-msg').textContent = 'Pick a .bin first.'; return; }
  if (f.size > 3.5 * 1024 * 1024) {
    el('ota-msg').textContent = 'Image too large for the OTA slot.';
    return;
  }
  if (!confirm(`Upload ${f.name} (${(f.size/1024).toFixed(0)} KB)? Audio goes silent during the update.`)) return;
  const msg = el('ota-msg');
  el('ota-barbox').style.display = '';
  el('ota-bar').style.width = '0%';
  el('ota-reboot').style.display = 'none';
  const xhr = new XMLHttpRequest();
  xhr.open('POST', '/ota');
  xhr.upload.onprogress = e => {
    if (e.lengthComputable)
      el('ota-bar').style.width = Math.min(100, e.loaded / e.total * 100).toFixed(0) + '%';
  };
  xhr.onload = () => {
    if (xhr.status === 200) {
      otaStatus();
      otaPoll = setInterval(otaStatus, 500);
    } else {
      msg.textContent = `Upload rejected (${xhr.status}) — ${xhr.responseText || 'audio restored.'}`;
      otaStatus();
    }
  };
  xhr.onerror = () => { msg.textContent = 'Connection lost — check /ota/status before retrying.'; };
  msg.textContent = 'Uploading — audio muted…';
  xhr.send(f);
};
if (el('ota-reboot')) el('ota-reboot').onclick = () => {
  if (!confirm('Reboot into the new firmware?')) return;
  fetch('/ota/reboot', {method: 'POST'});
  el('ota-msg').textContent = 'Rebooting…';
  setTimeout(refreshWifi, 8000);
};

// ---- PRESETS ------------------------------------------------------------
// Generic named-snapshot API the app exposes at GET /dpreset:
//   /dpreset            → {"presets":["name", ...]}
//   /dpreset?op=save&n=x   op=load|op=del → {"ok":true,"err":...}
function presetMsg(t) {
  const m = el('pl-msg'); if (m) m.textContent = t;
  setTimeout(() => { if (m) m.textContent = ''; }, 3000);
}
function refreshPresets() {
  if (!el('pl-list')) return;
  fetch('/dpreset').then(r => r.json()).then(d => {
    const list = el('pl-list');
    list.innerHTML = '';
    (d.presets || []).forEach(n => {
      const row = document.createElement('div');
      row.className = 'pl-row';
      const b = document.createElement('button');
      b.textContent = n;
      b.onclick = () => {
        list.querySelectorAll('button').forEach(x => x.classList.remove('active'));
        b.classList.add('active');
        fetch(`/dpreset?op=load&n=${encodeURIComponent(n)}`).then(r => r.json())
          .then(d => presetMsg(d.ok ? `loaded '${n}'` : `load failed: ${d.err || '?'}`));
      };
      const del = document.createElement('button');
      del.className = 'del'; del.textContent = '✕';
      del.onclick = () => {
        if (!confirm(`Delete preset '${n}'?`)) return;
        fetch(`/dpreset?op=del&n=${encodeURIComponent(n)}`).then(() => refreshPresets());
      };
      row.appendChild(b); row.appendChild(del);
      list.appendChild(row);
    });
    el('pl-count').textContent = (d.presets || []).length;
  }).catch(() => {});
}
if (el('pl-save')) el('pl-save').onclick = () => {
  const n = el('pl-name').value.trim();
  if (!n) { presetMsg('name the preset first'); return; }
  fetch(`/dpreset?op=save&n=${encodeURIComponent(n)}`).then(r => r.json())
    .then(d => { presetMsg(d.ok ? `saved '${n}'` : `save failed: ${d.err || '?'}`); refreshPresets(); });
};
