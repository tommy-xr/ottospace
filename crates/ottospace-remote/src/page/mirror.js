// A web or app pane of the Mac's, watched: its video, and the agent's ghost cursor drawn over it here, so
// it stays sharp and glides at this screen's rate. Its timings are the Mac's (`act.rs`), its marks simpler
// (`ghost.rs`): no tag, and the robot and the address stand at the page's top edge.
const video = document.querySelector('video'), says = document.getElementById('says')
const ghost = document.getElementById('ghost'), mark = document.getElementById('mark'), chip = document.getElementById('chip')
const calm = matchMedia('(prefers-reduced-motion: reduce)')
// Unseen while it has no frame: Android draws a play button on an empty one.
video.onloadeddata = video.onemptied = e => (video.style.opacity = +(e.type === 'loadeddata'))
const GLIDE = 300, HOLD = 700, LINGER = 4000, FADE = 300, SLIDE = 12
const wait = ms => new Promise(done => setTimeout(done, ms))
// The act shown, where the cursor is, and the last act told.
let act = null, at = null, last = {}
// The way back to the Mac, the finger or button down (where, and whether it pulls the page), and
// whether the pointer is over the page.
let told = null, down = null, over = false

// Where the page's point (x, y), of `size`, stands on this screen: the video is fitted, centred.
function place([x, y], [w, h]) {
  const scale = Math.min(innerWidth / w, innerHeight / h)
  return [(innerWidth - w * scale) / 2 + x * scale, (innerHeight - h * scale) / 2 + y * scale, scale]
}

function draw() {
  requestAnimationFrame(draw)
  // Android pauses it in a headset's long sleep, and leaves it so.
  if (video.srcObject && video.paused) video.play().catch(() => {})
  const now = performance.now()
  // It waits there from its mark's end, or the task's last use of the page.
  const leaves = act && act.gone ? Math.max(act.gone, act.touched) + LINGER : Infinity
  if (now > leaves + (calm.matches ? 0 : FADE)) act = at = null
  for (const part of [ghost, mark, chip]) part.style.display = 'none'
  if (!act) return
  const [w, h] = act.size, whole = act.mark === 'whole'
  // An act on the whole page leaves the cursor where it is, or at the page's top corner.
  const rest = act.whole ? act.from || [Math.max(w - 130, w / 2), 24] : [w * 0.35, 0], [x, y, wide, high] = act.target || [...rest, 0, 0]
  const from = act.from || [w - 24, 0], to = [x + wide / 2, y + high / 2]
  const part = calm.matches ? 1 : Math.min(1, (now - act.since) / GLIDE), eased = 1 - (1 - part) ** 3
  at = [from[0] + (to[0] - from[0]) * eased, from[1] + (to[1] - from[1]) * eased]
  const [left, top] = place(at, act.size), fades = Math.max(0, now - leaves) / FADE
  Object.assign(ghost.style, { display: 'block', fill: act.colour, opacity: 1 - fades, transform: `translate(${left}px, ${top}px)` })
  // Its marks go before the cursor, which waits there for the next act.
  if (part < 1 || (act.gone && now > act.gone)) return
  // There: its box outlined, or the page just inside its edge, and what the outline does not say.
  if (act.target || whole) {
    const [bx, by, bw, bh, out] = whole ? [0, 0, w, h, -3] : [x, y, wide, high, 3]
    const [l, t, scale] = place([bx, by], act.size)
    Object.assign(mark.style, { display: 'block', left: `${l - out - 2}px`, top: `${t - out - 2}px`, width: `${bw * scale + 2 * out}px`, height: `${bh * scale + 2 * out}px`, borderColor: act.mark_colour, background: `${act.mark_colour}${whole ? '0a' : '1a'}` })
  }
  const word = { key_cap: '\u2328', cross: '\u2715', whole: act.words, words: act.words, address: act.words }[act.mark]
  if (word) {
    chip.textContent = word
    Object.assign(chip.style, { display: 'block', left: `${left + 26}px`, top: `${top}px`, borderColor: act.mark_colour })
  }
}

// The agent's act on the pane, told beside the video. Null: none, or over.
function heard(told) {
  const now = performance.now()
  // The user is in the app on the Mac: its picture waits.
  says.textContent = told && told.live ? 'In use on the Mac' : ''
  if (!told || told.live) return void (act = at = null)
  // A read has the number of the act before it, but its own start.
  if (told.id !== last.id || told.at !== last.at) act = { since: now, from: at }
  const again = told.used !== last.used
  last = told
  if (!act) return
  Object.assign(act, told)
  if (again) act.touched = now
  // One read after another: the page's outline stays.
  if (told.ended && (!act.gone || (again && told.whole))) act.gone = Math.max(now, act.since + GLIDE) + HOLD
}

// Where (x, y) of this screen is on the page, 0 to 1; null off it.
function spot(x, y) {
  const size = [video.videoWidth, video.videoHeight], [left, top, scale] = place([0, 0], size)
  const on = [(x - left) / size[0] / scale, (y - top) / size[1] / scale]
  return on.every(part => part >= 0 && part <= 1) ? on : null
}

const tell = touch => { if (told && told.readyState === 'open') told.send(JSON.stringify(touch)) }

// Pointing at (x, y) of this screen: off the page, that it left, once.
function point(x, y) {
  const at = spot(x, y)
  if (at || over) tell(at ? { kind: 'move', at } : { kind: 'leave' })
  over = !!at
}

// The page at `at` moved by (x, y) of this screen's points.
function scroll(at, x, y) {
  if (!at) return
  const size = [video.videoWidth, video.videoHeight], scale = place([0, 0], size)[2]
  tell({ kind: 'scroll', at, by: [x / size[0] / scale, y / size[1] / scale] })
}

// One finger, or the left button, at a time. A tap is one that did not slide; one that did pulls the
// page, from where it went down.
addEventListener('pointerdown', e => {
  if (down || e.button) return
  down = { id: e.pointerId, at: spot(e.clientX, e.clientY), x: e.clientX, y: e.clientY, pulls: false }
})
addEventListener('pointermove', e => {
  if (!down) return point(e.clientX, e.clientY)
  if (e.pointerId !== down.id) return
  const x = e.clientX - down.x, y = e.clientY - down.y
  if (!down.pulls && Math.hypot(x, y) < SLIDE) return
  Object.assign(down, { x: e.clientX, y: e.clientY, pulls: true })
  scroll(down.at, x, y)
})
addEventListener('pointerup', e => {
  if (!down || e.pointerId !== down.id) return
  if (!down.pulls && down.at) tell({ kind: 'tap', at: down.at })
  down = null
})
addEventListener('pointercancel', e => { if (down && e.pointerId === down.id) down = null })
addEventListener('blur', () => { down = null })
document.documentElement.addEventListener('pointerleave', () => point(-1, -1))
addEventListener('wheel', e => {
  // Pixels, lines or pages.
  const unit = [1, 16, innerHeight][e.deltaMode]
  scroll(spot(e.clientX, e.clientY), -e.deltaX * unit, -e.deltaY * unit)
})

async function watch() {
  const link = new RTCPeerConnection()
  try {
    told = link.createDataChannel('told')
    told.onmessage = message => heard(JSON.parse(message.data))
    link.addTransceiver('video', { direction: 'recvonly' }).receiver.jitterBufferTarget = 0
    link.ontrack = event => { video.srcObject = new MediaStream([event.track]) }
    await link.setLocalDescription(await link.createOffer())
    while (link.iceGatheringState !== 'complete') await wait(20)
    const reply = await fetch(location.pathname, { method: 'POST', body: JSON.stringify(link.localDescription) })
    const answer = await reply.json()
    // Refused: what it showed is no longer this device's to see.
    if (!reply.ok) {
      video.srcObject = act = at = null
      throw Error(answer.error)
    }
    await link.setRemoteDescription(answer)
    await new Promise((_, end) => {
      link.onconnectionstatechange = () => {
        if (link.connectionState === 'connected') says.textContent = ''
        if (['failed', 'closed', 'disconnected'].includes(link.connectionState)) end(Error('Connection lost'))
      }
    })
  } finally {
    down = null
    link.close()
  }
}

draw()
;(async () => {
  for (;;) {
    await watch().catch(why => { says.textContent = `${why.message}: trying again` })
    await wait(2000)
  }
})()
