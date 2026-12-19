// RSRec — shared sample recorder / trimmer for RustInSynth web UIs.
// Client-side only: capture (mic or file), trim on a waveform, normalize,
// resample to the device rate and POST raw s16-LE mono to the firmware.
//
//   RSRec.open({
//     uri: '/sample?part=3',   // POST target (device-defined)
//     title: 'BD SAMPLE',      // dialog heading
//     maxSamples: 66000,       // hard output cap (drum: 66k @ 44.1k = 1.5 s)
//     rate: 44100,             // output sample rate (device rate)
//     onDone: json => {},      // called with the device's JSON reply
//   });
//
// Mic capture needs a secure context (HTTPS / localhost) — the REC button
// hides itself when navigator.mediaDevices is absent; FILE always works.
window.RSRec = (() => {
  let ov, cv, ctx2d, actx = null, cfg = null;
  let buf = null, inRate = 0;            // Float32 mono + its rate
  let selA = 0, selB = 0;                // trim bounds in input-rate samples
  let dragH = null;                      // 'a' | 'b' while dragging a handle
  let rec = null;                        // {stream,src,node,chunks,len}
  let playing = null;
  let statusEl, infoEl, recBtn, fileBtn, timeEl, normEl, sendBtn, prevBtn, fileIn, msgEl;

  function mk(tag, cls, txt) {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (txt != null) e.textContent = txt;
    return e;
  }
  const ac = () => (actx ||= new (window.AudioContext || window.webkitAudioContext)());

  function inject() {
    if (ov) return;
    const st = document.createElement('style');
    st.textContent = `
      .rsr-ov{position:fixed;inset:0;background:rgba(0,0,0,.78);z-index:99;
        display:flex;align-items:center;justify-content:center}
      .rsr-card{width:min(660px,94vw);background:var(--panel,#14161c);
        border:1px solid var(--panel-border,#333);border-radius:8px;padding:14px 16px;
        color:var(--fg,#ddd);font:13px/1.5 inherit;box-shadow:0 12px 40px #000c}
      .rsr-h{display:flex;justify-content:space-between;align-items:center;
        font-weight:700;letter-spacing:.08em;margin-bottom:10px}
      .rsr-card button{background:#1c1f26;border:1px solid var(--panel-border,#444);
        color:var(--fg,#ddd);border-radius:4px;padding:5px 12px;cursor:pointer;font:inherit}
      .rsr-card button:hover{border-color:var(--toxic,#e0401e)}
      .rsr-x{padding:2px 9px!important}
      .rsr-src{display:flex;gap:8px;align-items:center;margin-bottom:10px}
      .rsr-rec.on{background:#c22;border-color:#f66;color:#fff;animation:rsr-b 1s infinite}
      @keyframes rsr-b{50%{opacity:.55}}
      .rsr-time{margin-left:auto;font-variant-numeric:tabular-nums;opacity:.8}
      .rsr-cv{width:100%;height:150px;display:block;background:#0b0d11;
        border:1px solid var(--panel-border,#333);border-radius:4px;
        touch-action:none;cursor:crosshair}
      .rsr-info{min-height:20px;padding:6px 2px;opacity:.85;
        font-variant-numeric:tabular-nums}
      .rsr-ctl{display:flex;gap:10px;align-items:center}
      .rsr-ctl label{display:flex;gap:5px;align-items:center;cursor:pointer;user-select:none}
      .rsr-send{margin-left:auto;border-color:var(--toxic,#e0401e)!important;
        color:var(--toxic-light,#fff)!important}
      .rsr-send:disabled{opacity:.35;cursor:default}
      .rsr-msg{min-height:18px;padding-top:6px;color:var(--gold,#c9a227)}`;
    document.head.appendChild(st);
    ov = mk('div', 'rsr-ov');
    const card = mk('div', 'rsr-card');
    const h = mk('div', 'rsr-h');
    const title = mk('span', 'rsr-title');
    const x = mk('button', 'rsr-x', '✕');
    h.append(title, x);
    const src = mk('div', 'rsr-src');
    recBtn = mk('button', 'rsr-rec', '● REC');
    fileBtn = mk('button', 'rsr-file', 'FILE…');
    timeEl = mk('span', 'rsr-time');
    src.append(recBtn, fileBtn, timeEl);
    cv = mk('canvas', 'rsr-cv');
    cv.width = 620; cv.height = 150;
    ctx2d = cv.getContext('2d');
    infoEl = mk('div', 'rsr-info', 'load or record a sample');
    const ctl = mk('div', 'rsr-ctl');
    const lab = mk('label');
    normEl = document.createElement('input');
    normEl.type = 'checkbox'; normEl.checked = true;
    lab.append(normEl, document.createTextNode('normalize'));
    prevBtn = mk('button', 'rsr-prev', '▶');
    sendBtn = mk('button', 'rsr-send', 'SEND ▸');
    sendBtn.disabled = true;
    ctl.append(lab, prevBtn, sendBtn);
    msgEl = mk('div', 'rsr-msg');
    fileIn = document.createElement('input');
    fileIn.type = 'file'; fileIn.accept = 'audio/*'; fileIn.style.display = 'none';
    card.append(h, src, cv, infoEl, ctl, msgEl, fileIn);
    ov.appendChild(card);
    document.body.appendChild(ov);
    x.onclick = close;
    ov.onpointerdown = e => { if (e.target === ov) close(); };
    recBtn.onclick = toggleRec;
    fileBtn.onclick = () => fileIn.click();
    fileIn.onchange = loadFile;
    prevBtn.onclick = preview;
    sendBtn.onclick = send;
    cv.addEventListener('pointerdown', ev => {
      if (!buf) return;
      const f = xToFrac(ev);
      dragH = Math.abs(f - selA / buf.length) < Math.abs(f - selB / buf.length) ? 'a' : 'b';
      moveH(f); ev.preventDefault();
    });
    window.addEventListener('pointermove', ev => { if (dragH) moveH(xToFrac(ev)); });
    window.addEventListener('pointerup', () => dragH = null);
  }
  function xToFrac(ev) {
    const r = cv.getBoundingClientRect();
    return Math.min(1, Math.max(0, (ev.clientX - r.left) / r.width));
  }
  function moveH(f) {
    const s = Math.round(f * buf.length);
    if (dragH === 'a') selA = Math.min(s, selB - 64);
    else selB = Math.max(s, selA + 64);
    selA = Math.max(0, selA); selB = Math.min(buf.length, selB);
    draw(); info();
  }

  function setBuf(data, rate) {
    stopRec(); stopPlay();
    buf = data; inRate = rate;
    selA = 0; selB = data.length;
    sendBtn.disabled = data.length < 128;
    draw(); info();
    statusEl && (msgEl.textContent = '');
  }
  function info() {
    if (!buf) { infoEl.textContent = 'load or record a sample'; return; }
    const inSec = (selB - selA) / inRate;
    const outSmp = Math.round((selB - selA) * cfg.rate / inRate);
    const cap = cfg.maxSamples / cfg.rate;
    infoEl.textContent = outSmp > cfg.maxSamples
      ? `sel ${inSec.toFixed(2)}s → capped at ${cap.toFixed(2)}s (${cfg.maxSamples} smp)`
      : `sel ${inSec.toFixed(2)}s → ${outSmp} smp @ ${cfg.rate / 1000} kHz (max ${cap.toFixed(2)}s)`;
  }
  function draw() {
    const w = cv.width, h = cv.height, g = ctx2d;
    g.clearRect(0, 0, w, h);
    g.fillStyle = '#0b0d11'; g.fillRect(0, 0, w, h);
    if (!buf || !buf.length) {
      g.fillStyle = '#555'; g.font = '13px inherit';
      g.fillText('—', w / 2, h / 2);
      return;
    }
    const acc = getComputedStyle(document.documentElement)
      .getPropertyValue('--toxic').trim() || '#e0401e';
    const mid = h / 2;
    g.strokeStyle = acc; g.beginPath();
    for (let x = 0; x < w; x++) {
      const i0 = Math.floor(x * buf.length / w), i1 = Math.max(i0 + 1, Math.floor((x + 1) * buf.length / w));
      let mn = 1, mx = -1;
      for (let i = i0; i < i1; i++) { const v = buf[i]; if (v < mn) mn = v; if (v > mx) mx = v; }
      g.moveTo(x + .5, mid - mx * mid * .92);
      g.lineTo(x + .5, mid - mn * mid * .92 + 1);
    }
    g.stroke();
    const a = selA / buf.length * w, b = selB / buf.length * w;
    g.fillStyle = 'rgba(0,0,0,.62)';
    g.fillRect(0, 0, a, h); g.fillRect(b, 0, w - b, h);
    g.fillStyle = acc;
    g.fillRect(a - 1, 0, 2, h); g.fillRect(b - 1, 0, 2, h);
    g.fillRect(a - 5, 0, 10, 12); g.fillRect(b - 5, 0, 10, 12);
    g.fillRect(a - 5, h - 12, 10, 12); g.fillRect(b - 5, h - 12, 10, 12);
  }

  // ---- capture ----
  async function toggleRec() { rec ? stopRec() : startRec(); }
  async function startRec() {
    msgEl.textContent = 'requesting mic…';
    let stream;
    try {
      stream = await navigator.mediaDevices.getUserMedia({
        audio: { channelCount: 1, echoCancellation: false,
                 noiseSuppression: false, autoGainControl: false }
      });
    } catch (e) { msgEl.textContent = 'mic denied: ' + (e.name || e); return; }
    const c = ac();
    if (c.state === 'suspended') await c.resume();
    const src = c.createMediaStreamSource(stream);
    const chunks = []; let len = 0;
    const sink = c.createGain(); sink.gain.value = 0; sink.connect(c.destination);
    let node;
    if (c.audioWorklet) {
      const code = 'class R extends AudioWorkletProcessor{process(i){const c=i[0]&&i[0][0];if(c&&c.length)this.port.postMessage(c.slice(0));return true}}registerProcessor("rsr",R)';
      const url = URL.createObjectURL(new Blob([code], { type: 'application/javascript' }));
      await c.audioWorklet.addModule(url); URL.revokeObjectURL(url);
      node = new AudioWorkletNode(c, 'rsr');
      node.port.onmessage = e => { chunks.push(e.data); len += e.data.length; tick(len / c.sampleRate); };
    } else {
      node = c.createScriptProcessor(4096, 1, 1);
      node.onaudioprocess = e => {
        const d = e.inputBuffer.getChannelData(0).slice(0);
        chunks.push(d); len += d.length; tick(len / c.sampleRate);
      };
    }
    src.connect(node); node.connect(sink);
    rec = { stream, src, node, sink, chunks, len };
    recBtn.classList.add('on'); recBtn.textContent = '■ STOP';
    msgEl.textContent = 'recording…';
  }
  function tick(sec) { timeEl.textContent = sec.toFixed(1) + 's'; }
  function stopRec() {
    if (!rec) return;
    const { stream, src, node, sink, chunks, len } = rec; rec = null;
    src.disconnect(); node.disconnect(); sink.disconnect();
    stream.getTracks().forEach(t => t.stop());
    recBtn.classList.remove('on'); recBtn.textContent = '● REC';
    timeEl.textContent = '';
    if (!len) { msgEl.textContent = 'nothing captured'; return; }
    const out = new Float32Array(len); let o = 0;
    for (const ch of chunks) { out.set(ch, o); o += ch.length; }
    setBuf(out, ac().sampleRate);
  }
  async function loadFile() {
    const f = fileIn.files[0]; fileIn.value = '';
    if (!f) return;
    msgEl.textContent = 'decoding ' + f.name + '…';
    try {
      const ab = await ac().decodeAudioData(await f.arrayBuffer());
      const n = ab.length, out = new Float32Array(n);
      for (let ch = 0; ch < ab.numberOfChannels; ch++) {
        const d = ab.getChannelData(ch), g = 1 / ab.numberOfChannels;
        for (let i = 0; i < n; i++) out[i] += d[i] * g;
      }
      setBuf(out, ab.sampleRate);
      msgEl.textContent = f.name + ' — trim, then SEND';
    } catch (e) { msgEl.textContent = 'decode failed: ' + e; }
  }

  // ---- preview + send ----
  function stopPlay() { if (playing) { try { playing.stop(); } catch (_) {} playing = null; } }
  function preview() {
    if (!buf) return;
    stopPlay();
    const c = ac(), n = selB - selA;
    const b = c.createBuffer(1, n, inRate);
    b.getChannelData(0).set(buf.subarray(selA, selB));
    const s = c.createBufferSource(); s.buffer = b; s.connect(c.destination);
    s.onended = () => playing = null; s.start(); playing = s;
  }
  async function send() {
    if (!buf || !cfg) return;
    stopPlay(); sendBtn.disabled = true;
    msgEl.textContent = 'rendering…';
    const n = selB - selA;
    const src = buf.subarray(selA, selB);
    let peak = 0;
    for (let i = 0; i < n; i++) { const v = Math.abs(src[i]); if (v > peak) peak = v; }
    const g = normEl.checked && peak > 1e-6 ? 0.98 / peak : 1;
    let outLen = Math.round(n * cfg.rate / inRate);
    const capped = outLen > cfg.maxSamples;
    if (capped) outLen = cfg.maxSamples;
    const inLen = Math.min(n, Math.ceil(outLen * inRate / cfg.rate));
    const off = new OfflineAudioContext(1, outLen, cfg.rate);
    const ob = off.createBuffer(1, inLen, inRate);
    const od = ob.getChannelData(0);
    for (let i = 0; i < inLen; i++) od[i] = src[i] * g;
    const bs = off.createBufferSource(); bs.buffer = ob; bs.connect(off.destination); bs.start();
    const rb = await off.startRendering();
    const ch = rb.getChannelData(0);
    const fi = Math.min(128, outLen >> 1), fo = Math.min(512, outLen >> 1);
    for (let i = 0; i < fi; i++) ch[i] *= i / fi;
    for (let i = 0; i < fo; i++) ch[outLen - 1 - i] *= i / fo;
    const pcm = new Int16Array(outLen);
    for (let i = 0; i < outLen; i++) {
      const v = Math.max(-1, Math.min(1, ch[i]));
      pcm[i] = Math.round(v * 32767);
    }
    msgEl.textContent = 'sending…';
    try {
      const r = await fetch(cfg.uri, { method: 'POST', body: pcm.buffer });
      const j = await r.json();
      cfg.onDone && cfg.onDone(j);
      close();
    } catch (e) {
      msgEl.textContent = 'send failed: ' + e;
      sendBtn.disabled = false;
    }
  }
  function close() { stopRec(); stopPlay(); ov.style.display = 'none'; }
  function open(c) {
    inject(); cfg = c;
    ov.querySelector('.rsr-title').textContent = c.title || 'SAMPLE';
    msgEl.textContent = '';
    if (navigator.mediaDevices && navigator.mediaDevices.getUserMedia) {
      recBtn.style.display = '';
    } else {
      recBtn.style.display = 'none';
      msgEl.textContent = 'mic needs HTTPS (or localhost) — FILE works';
    }
    sendBtn.disabled = !buf || buf.length < 128;
    ov.style.display = 'flex'; draw(); info();
  }
  return { open };
})();
