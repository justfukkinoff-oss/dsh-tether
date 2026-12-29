// AI Engine experience layer (zero-jargon front end for the on-device runtime).
//
//   First launch:  3-step welcome (unpack -> optional Web Search card -> Open Assistant)
//   Later launches: calm home card with a status dot, "Add New Skills", tucked-away
//                   Troubleshooting (Repair Engine / Copy Diagnostic Log)
//   Progress:      dsh-friendly-status events drive the modal; dsh-friendly-banner events
//                   show the one-time helper download note. Raw output never reaches the UI.
//
// All wording here is checked by scripts/check-ui-words.mjs: no technical vocabulary.
(() => {
  const T = window.__TAURI__ || {}
  const invoke = T.core && T.core.invoke
  const listen = T.event && T.event.listen
  if (!invoke) return
  const $ = (id) => document.getElementById(id)

  const ONBOARD_KEY = 'dsh-tether:ai-welcome-v1'
  const WEB_PACKAGE = '@linxin666/dsh-web-all'
  const UNPACK_TITLE = 'Unpacking your AI Engine on your phone...'
  const UNPACK_SUB = 'No account needed.'
  const BANNER_DEFAULT = 'Setting up extra tools for this skill (one-time download)...'
  const NETWORK_MSG = "We couldn't reach the internet. Check your Wi-Fi or mobile data and tap Try Again."
  const STORAGE_MSG = 'Your phone is running low on storage space. Free up about 500 MB and tap Try Again.'
  const DEFAULT_MSG = 'Something hiccuped while setting that up. Tap Try Again — it usually works on the second try.'

  const prefs = {
    get(key) { try { return localStorage.getItem(key) } catch { return null } },
    set(key, value) { try { localStorage.setItem(key, value) } catch {} },
  }

  // —— state ——
  let step = 1
  let modalMode = 'idle' // idle | progress | repair | error
  let lastPackage = null
  let installBusy = false
  let repairBusy = false
  let lastPrompt = ''
  let engineReady = false
  let engineRunning = false

  // —— wording helpers ——
  const PHASE_LABEL = {
    unpacking: 'Unpacking',
    preparing: 'Getting ready',
    installing: 'Adding skill',
    finishing: 'Almost done',
    unpack_done: 'Unpacking',
    starting: 'Starting',
    ready: 'Ready to Chat',
    done: 'All done',
    error: 'Something went wrong',
  }
  const phaseLabel = (phase) => PHASE_LABEL[phase] || 'Getting ready'

  /** Backend errors are already friendly English; map any stray raw text to the calm default. */
  function friendlyError(err) {
    const raw = String((err && err.message) || err || '')
    if (raw === NETWORK_MSG || raw === STORAGE_MSG || raw === DEFAULT_MSG) return raw
    if (/couldn.t reach the internet|network|dns|timed? ?out|offline/i.test(raw)) return NETWORK_MSG
    if (/storage|space|ENOSPC|disk/i.test(raw)) return STORAGE_MSG
    return DEFAULT_MSG
  }

  // —— progress modal ——
  function showModal() { $('ai-modal').hidden = false }

  function hideModal() {
    $('ai-modal').hidden = true
    modalMode = 'idle'
  }

  function setModal(p) {
    const phase = p.phase || 'preparing'
    const progress = Math.max(0, Math.min(100, Number(p.progress) || 0))
    const modal = $('ai-modal-card')
    modal.dataset.state = phase === 'error' ? 'error' : (phase === 'done' || phase === 'ready') ? 'done' : 'progress'
    $('ai-modal-badge').dataset.phase = phase
    $('ai-modal-phase').textContent = phaseLabel(phase)
    $('ai-modal-title').textContent = p.title || ''
    $('ai-modal-sub').textContent = p.subtitle || ''
    $('ai-modal-bar').style.width = `${progress}%`
    $('ai-modal-progress').setAttribute('aria-valuenow', String(progress))
    $('ai-modal-retry').hidden = true
    $('ai-modal-close').hidden = true
    $('ai-modal-note').hidden = true
  }

  function showModalError(err) {
    modalMode = 'error'
    showModal()
    const modal = $('ai-modal-card')
    modal.dataset.state = 'error'
    $('ai-modal-badge').dataset.phase = 'error'
    $('ai-modal-phase').textContent = PHASE_LABEL.error
    $('ai-modal-title').textContent = 'We hit a snag'
    $('ai-modal-sub').textContent = friendlyError(err)
    $('ai-modal-note').hidden = true
    $('ai-modal-retry').hidden = false
    $('ai-modal-close').hidden = !$('ai-onboard').hidden
  }

  // —— first-run step navigation ——
  function setStep(next) {
    step = next
    $('ai-onboard').querySelectorAll('.ai-step').forEach((el) => {
      el.classList.toggle('ai-hidden', Number(el.dataset.step) !== next)
    })
  }

  function setUnpackProgress(p) {
    const progress = Math.max(0, Math.min(100, Number(p.progress) || 0))
    const bar = $('ai-unpack-bar')
    bar.style.width = `${progress}%`
    $('ai-unpack-progress').setAttribute('aria-valuenow', String(progress))
    $('ai-unpack-label').textContent = p.message || (progress < 100 ? 'Getting things ready...' : 'All set.')
  }

  async function startUnpack() {
    const next = $('ai-unpack-next')
    next.hidden = true
    next.textContent = 'Continue'
    next.dataset.mode = 'continue'
    setUnpackProgress({ progress: 3 })
    try {
      await invoke('engine_bootstrap')
      setUnpackProgress({ progress: 100, message: 'All set.' })
      next.hidden = false
      next.dataset.mode = 'continue'
      engineReady = true
    } catch (err) {
      $('ai-unpack-label').textContent = friendlyError(err)
      next.hidden = false
      next.textContent = 'Try Again'
      next.dataset.mode = 'retry'
    }
  }

  // —— skills ——
  async function installSkill(pkg) {
    if (installBusy) return
    installBusy = true
    lastPackage = pkg
    modalMode = 'progress'
    showModal()
    setModal({
      phase: 'installing',
      title: 'Adding your new skill...',
      subtitle: 'This only takes a moment.',
      progress: 12,
    })
    try {
      await invoke('install_skill', { package: pkg })
      installBusy = false
      hideModal()
      setStep(3)
    } catch (err) {
      installBusy = false
      showModalError(err)
    }
  }

  async function addWebSearch(btn) {
    if (btn) btn.disabled = true
    try { await installSkill(WEB_PACKAGE) } finally { if (btn) btn.disabled = false }
  }

  // —— assistant ——
  function setChatState(text) { $('ai-chat-state').textContent = text }

  async function openAssistant(prompt) {
    prefs.set(ONBOARD_KEY, 'done')
    $('ai-onboard').hidden = true
    $('ai-home').hidden = true
    $('ai-chat').hidden = false
    lastPrompt = prompt || ''
    $('ai-chat-start').hidden = false
    $('ai-frame').hidden = true
    $('ai-frame').removeAttribute('src')
    $('ai-chat-prompt').hidden = !lastPrompt
    $('ai-chat-prompt').textContent = lastPrompt ? `Try asking: ${lastPrompt}` : ''
    $('ai-chat-start').querySelectorAll('.ai-prompt').forEach((b) => {
      b.classList.toggle('ai-hidden', !lastPrompt || b.dataset.prompt !== lastPrompt)
    })
    $('ai-chat-retry').hidden = true
    setChatState('Getting your assistant ready...')
    try {
      const res = await invoke('engine_start')
      const url = res && res.url
      if (!url) throw new Error('no url')
      engineRunning = true
      $('ai-frame').src = url
      $('ai-frame').hidden = false
      $('ai-chat-start').hidden = true
      setChatState('Ready to Chat')
      refreshHome()
    } catch (err) {
      engineRunning = false
      setChatState(friendlyError(err))
      $('ai-chat-retry').hidden = false
      refreshHome()
    }
  }

  async function refreshHome() {
    try {
      const info = await invoke('engine_status')
      engineReady = !!(info && info.ready)
      engineRunning = !!(info && info.running)
    } catch {
      engineReady = false
    }
    const live = engineReady || engineRunning
    const dot = $('ai-dot')
    dot.classList.toggle('ready', live)
    dot.classList.toggle('busy', !live)
    $('ai-status-text').textContent = live ? 'Your AI is Ready' : 'Getting your AI ready...'
    $('ai-status-hint').textContent = live
      ? 'Ask anything, anytime. Everything stays on your phone.'
      : 'Tap Open Assistant to finish setting things up.'
    $('ai-dot').setAttribute('aria-label', live ? 'Your AI is Ready' : 'Getting your AI ready')
  }

  // —— troubleshooting ——
  async function repairEngine() {
    if (repairBusy) return
    repairBusy = true
    modalMode = 'repair'
    showModal()
    setModal({ phase: 'unpacking', title: UNPACK_TITLE, subtitle: UNPACK_SUB, progress: 2 })
    $('ai-modal-phase').textContent = 'Repairing Engine'
    try {
      await invoke('engine_repair')
      repairBusy = false
      setModal({ phase: 'done', title: 'All done!', subtitle: 'Your AI Engine is ready to use again.', progress: 100 })
      $('ai-modal-phase').textContent = 'Ready to Chat'
      setTimeout(() => { if (modalMode === 'repair_done') hideModal(); refreshHome() }, 900)
      modalMode = 'repair_done'
    } catch (err) {
      repairBusy = false
      showModalError(err)
      $('ai-modal-close').hidden = false
    }
  }

  async function copyDiagnosticLog(btn) {
    const original = 'Copy Diagnostic Log'
    let text = ''
    try { text = await invoke('diagnostic_log') } catch { text = '' }
    if (!text) text = 'No diagnostic log was found on this phone.'
    let copied = false
    try { await navigator.clipboard.writeText(text); copied = true } catch { copied = false }
    if (!copied && T.clipboardManager && T.clipboardManager.writeText) {
      try { await T.clipboardManager.writeText(text); copied = true } catch { copied = false }
    }
    btn.textContent = copied ? 'Copied' : 'Could not copy'
    setTimeout(() => { btn.textContent = original }, 1800)
  }

  // —— skills sheet ——
  function openSheet() {
    $('ai-skill-mask').hidden = false
    $('ai-skills-sheet').hidden = false
  }
  function closeSheet() {
    $('ai-skill-mask').hidden = true
    $('ai-skills-sheet').hidden = true
  }

  // —— engine events (never show raw output) ——
  if (listen) {
    listen('dsh-friendly-status', (e) => {
      const p = e.payload || {}
      const onboardingOpen = !$('ai-onboard').hidden
      if (p.phase === 'unpacking' || p.phase === 'unpack_done') {
        if (onboardingOpen) setUnpackProgress(p)
        if (modalMode === 'repair' || modalMode === 'repair_done') {
          setModal({ phase: 'unpacking', title: UNPACK_TITLE, subtitle: UNPACK_SUB, progress: p.progress || 0 })
          $('ai-modal-phase').textContent = 'Repairing Engine'
          if (String(p.title || '').toLowerCase().includes('almost')) {
            $('ai-modal-title').textContent = p.title
            $('ai-modal-sub').textContent = p.subtitle || ''
          }
        }
        return
      }
      if (modalMode === 'progress') {
        setModal(p)
      }
    }).catch(() => {})

    listen('dsh-friendly-banner', (e) => {
      const p = e.payload || {}
      const visible = !!p.visible
      $('ai-banner').hidden = !visible
      if (visible) $('ai-banner-text').textContent = p.message || BANNER_DEFAULT
    }).catch(() => {})
  }

  // —— wiring ——
  $('ai-unpack-next').addEventListener('click', () => {
    if ($('ai-unpack-next').dataset.mode === 'retry') { startUnpack(); return }
    setStep(2)
  })
  $('ai-add-web').addEventListener('click', (e) => addWebSearch(e.currentTarget))
  $('ai-skip-web').addEventListener('click', () => setStep(3))
  $('ai-sheet-add-web').addEventListener('click', async (e) => {
    const btn = e.currentTarget
    btn.disabled = true
    closeSheet()
    try {
      await installSkill(WEB_PACKAGE)
      if (!$('ai-onboard').hidden) setStep(3)
    } finally { btn.disabled = false }
  })
  $('ai-sheet-close').addEventListener('click', closeSheet)
  $('ai-skill-mask').addEventListener('click', closeSheet)

  const openers = [$('ai-open-assistant'), $('ai-open-assistant-2')]
  openers.forEach((btn) => btn.addEventListener('click', () => openAssistant('')))
  document.querySelectorAll('#ai-onboard .ai-prompt, #ai-chat-start .ai-prompt').forEach((btn) => {
    btn.addEventListener('click', () => openAssistant(btn.dataset.prompt || ''))
  })

  $('ai-add-skills').addEventListener('click', openSheet)
  $('ai-repair').addEventListener('click', repairEngine)
  $('ai-copy-log').addEventListener('click', (e) => copyDiagnosticLog(e.currentTarget))
  $('ai-more').addEventListener('click', () => {
    $('ai-home').hidden = true
    $('ai-home-fab').hidden = false
  })
  $('ai-home-fab').addEventListener('click', () => {
    $('ai-home-fab').hidden = true
    $('ai-home').hidden = false
    refreshHome()
  })

  $('ai-chat-back').addEventListener('click', () => {
    $('ai-chat').hidden = true
    if (prefs.get(ONBOARD_KEY) === 'done') {
      $('ai-home').hidden = false
      refreshHome()
    }
  })
  $('ai-chat-retry').addEventListener('click', () => openAssistant(lastPrompt))

  $('ai-modal-retry').addEventListener('click', () => {
    if (modalMode === 'repair' || modalMode === 'repair_done') { repairEngine(); return }
    if (lastPackage) {
      const pkg = lastPackage
      hideModal()
      installSkill(pkg).then(() => {
        if (!$('ai-onboard').hidden) setStep(3)
      })
    }
  })
  $('ai-modal-close').addEventListener('click', hideModal)

  // —— start ——
  async function start() {
    if (prefs.get(ONBOARD_KEY) === 'done') {
      $('ai-onboard').hidden = true
      $('ai-home').hidden = false
      await refreshHome()
      return
    }
    $('ai-onboard').hidden = false
    $('ai-home').hidden = true
    setStep(1)
    await startUnpack()
  }

  // Wait for the shell's own boot to settle so our layer sits on top of a ready page.
  if (document.readyState === 'loading') document.addEventListener('DOMContentLoaded', () => { start() }, { once: true })
  else start()
})()
