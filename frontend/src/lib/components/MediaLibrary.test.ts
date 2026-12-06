// @ts-expect-error Vitest's SSR condition exposes server-only mount; this test needs Svelte's client entry.
import { mount, tick, unmount } from '../../../node_modules/svelte/src/index-client.js'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
// Load the lazy panels during test collection so their compilation cannot consume the DOM polling window.
import '$lib/analysis/SourceShotReview.svelte'
import '$lib/proxy/ProxyControls.svelte'

import { state } from '$lib/state/store.svelte.js'
import { authState } from '$lib/state/auth.svelte.js'
import { defaultSceneDescriptionPreferences, setSceneDescriptionPreferences } from '$lib/state/sceneDescriptionPreferences.svelte.js'
import { proxyController } from '$lib/proxy/state.svelte.js'
import type { MediaEntry } from '$lib/types.js'
import MediaLibrary from './MediaLibrary.svelte'

let target: HTMLDivElement
let component: ReturnType<typeof mount> | null = null

function libraryItems(): MediaEntry[] {
  return [
    {
      id: 'voice/one',
      kind: 'source',
      filename: 'voice.webm',
      url: '/files/sources/voice.webm',
      mediaType: 'audio',
      title: 'Client interview',
      favorite: true,
      tags: ['Client A', 'Draft'],
      duration: 12,
      createdAt: 2,
    },
    {
      id: 'video-two',
      kind: 'source',
      filename: 'b-roll.mp4',
      url: '/files/sources/b-roll.mp4',
      mediaType: 'video',
      title: 'City B-roll',
      favorite: false,
      tags: ['Exterior'],
      duration: 20,
      width: 1920,
      height: 1080,
      createdAt: 1,
    },
  ]
}

async function settle(): Promise<void> {
  await Promise.resolve()
  await Promise.resolve()
  await tick()
}

function inputByLabel(label: string): HTMLInputElement {
  const result = [...target.querySelectorAll('label')].find((candidate) =>
    candidate.textContent?.includes(label),
  )?.querySelector('input')
  if (!(result instanceof HTMLInputElement)) throw new Error(`Input not found: ${label}`)
  return result
}

function buttonByText(root: ParentNode, text: string): HTMLButtonElement {
  const result = [...root.querySelectorAll('button')].find(
    (candidate) => candidate.textContent?.trim() === text,
  )
  if (!(result instanceof HTMLButtonElement)) throw new Error(`Button not found: ${text}`)
  return result
}

beforeEach(() => {
  setSceneDescriptionPreferences(defaultSceneDescriptionPreferences)
  proxyController.resetForTests()
  state.library = libraryItems()
  target = document.createElement('div')
  document.body.append(target)
})

afterEach(async () => {
  if (component) await unmount(component)
  component = null
  vi.unstubAllGlobals()
  target.remove()
  state.library = []
  state.capabilities = null
  authState.token = null
  proxyController.resetForTests()
})

describe('MediaLibrary', () => {
  it('processes scene descriptions serially, stops after the current scene and resumes unfinished rows', async () => {
    authState.token = 'scene-reviewer'
    const sourceHash = 'b'.repeat(64)
    let finishFirst!: (response: Response) => void
    const first = new Promise<Response>(resolve => { finishFirst = resolve })
    const requested: number[] = []
    const cache = new Map<number, { text: string; tags: string[] }>()
    const fetchMock = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/api/library/video-two/shots') {
        return Response.json({
          version: 1, sourceHash, durationTicks: 3_000_000, floor: 0.05,
          cuts: [1_000_000, 2_000_000].map(tick => ({ tick, score: 0.8 })),
        })
      }
      if (path === '/api/library/video-two/shots/descriptions') {
        const body = JSON.parse(String(init?.body)) as {
          expectedSourceHash: string
          spans: { startTicks: number; endTicks: number }[]
        }
        expect(body.expectedSourceHash).toBe(sourceHash)
        return Response.json(body.spans.flatMap(span => {
          const description = cache.get(span.startTicks)
          return description ? [{ span, description }] : []
        }))
      }
      expect(path).toBe('/api/library/video-two/shots/describe')
      const { span } = JSON.parse(String(init?.body))
      requested.push(span.startTicks)
      if (requested.length === 1) {
        const response = await first
        cache.set(span.startTicks, await response.clone().json())
        return response
      }
      if (requested.length === 2) return Response.json({ error: 'Модель временно недоступна' }, { status: 503 })
      const description = { text: `Описание кадра ${span.startTicks}`, tags: [] }
      cache.set(span.startTicks, description)
      return Response.json(description)
    })
    vi.stubGlobal('fetch', fetchMock)
    component = mount(MediaLibrary, { target })
    await settle()
    const toggle = target.querySelector<HTMLButtonElement>('[aria-label="Сцены · City B-roll"]')!
    toggle.click()
    await vi.waitFor(() => buttonByText(target, 'Анализировать исходник'))
    buttonByText(target, 'Анализировать исходник').click()
    await vi.waitFor(() => expect(buttonByText(target, 'Описать все сцены (3)').disabled).toBe(false))
    buttonByText(target, 'Описать все сцены (3)').click()
    await vi.waitFor(() => expect(requested).toEqual([0]))
    expect(target.textContent).toContain('Готово 0 из 3')
    buttonByText(target, 'Остановить после текущей сцены').click()
    await tick()
    expect(target.textContent).toContain('останавливаю…')
    finishFirst(Response.json({ text: 'Первое описание', tags: [] }))
    await vi.waitFor(() => expect(target.textContent).toContain('Пакет остановлен. Готово 1 из 3.'))
    expect(target.textContent).toContain('Первое описание')
    expect(requested).toEqual([0])

    buttonByText(target, 'Описать все сцены (2)').click()
    await vi.waitFor(() => expect(target.textContent).toContain('Модель временно недоступна'))
    expect(requested).toEqual([0, 1_000_000])
    buttonByText(target, 'Описать все сцены (2)').click()
    await vi.waitFor(() => expect(target.textContent).toContain('Все сцены описаны'))
    expect(requested).toEqual([0, 1_000_000, 1_000_000, 2_000_000])
    expect(target.textContent).toContain('Первое описание')
    expect(target.textContent).toContain('Описание кадра 2000000')

    toggle.click()
    await tick()
    toggle.click()
    await vi.waitFor(() => buttonByText(target, 'Анализировать исходник'))
    buttonByText(target, 'Анализировать исходник').click()
    await vi.waitFor(() => expect(target.textContent).toContain('Все сцены описаны'))
    expect(target.textContent).toContain('Первое описание')
    expect(target.textContent).toContain('Описание кадра 2000000')
    expect(requested).toEqual([0, 1_000_000, 1_000_000, 2_000_000])
  })

  it('reviews, measures and describes scenes of an unplaced library video and compares frames', async () => {
    authState.token = 'scene-reviewer'
    const sourceHash = 'a'.repeat(64)
    const scan = {
      version: 1, sourceHash, durationTicks: 2_000_000, floor: 0.05,
      cuts: [{ tick: 1_000_000, score: 0.8 }],
    }
    const fetchMock = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/api/library/video-two/shots') return Response.json(scan)
      if (path === '/api/library/video-two/shots/descriptions') return Response.json([])
      if (path === '/api/library/video-two/shots/measure') {
        const { spans, expectedSourceHash } = JSON.parse(String(init?.body))
        expect(expectedSourceHash).toBe(sourceHash)
        expect(spans).toEqual([{ startTicks: 0, endTicks: 2_000_000 }])
        return Response.json([{ span: spans[0], brightness: 0.25, motion: 0.5, sharpness: 0.125, flags: [] }])
      }
      if (path === '/api/library/video-two/compare-frames') {
        const ticks = JSON.parse(String(init?.body))
        expect(ticks).toEqual({ leftTick: 123_456, rightTick: 1_999_999 })
        return Response.json({ ...ticks, similarity: 0.75, motion: 0.25 })
      }
      if (path === '/api/library/video-two/shots/describe') {
        expect(new Headers(init?.headers).get('authorization')).toBe('Bearer scene-reviewer')
        expect(JSON.parse(String(init?.body))).toEqual({
          span: { startTicks: 0, endTicks: 2_000_000 },
          expectedSourceHash: sourceHash,
          focus: 'shot-type',
          language: 'ja',
          fps: 2,
        })
        return Response.json({ text: 'Панорама города', tags: ['общий план', 'улица'] })
      }
      throw new Error(`Unexpected request: ${path}`)
    })
    vi.stubGlobal('fetch', fetchMock)
    component = mount(MediaLibrary, { target })
    await settle()

    expect(target.querySelector('[aria-label="Сцены · Client interview"]')).toBeNull()
    const toggle = target.querySelector<HTMLButtonElement>('[aria-label="Сцены · City B-roll"]')!
    toggle.click()
    await vi.waitFor(() => buttonByText(target, 'Анализировать исходник'))
    expect(fetchMock).not.toHaveBeenCalled()
    buttonByText(target, 'Анализировать исходник').click()
    const rows = () => target.querySelectorAll('[aria-label="Сцены исходника"] li')
    await vi.waitFor(() => expect(rows()).toHaveLength(2))
    target.querySelector<HTMLInputElement>('.cuts input[type="checkbox"]')!.click()
    await tick()
    expect(rows()).toHaveLength(1)
    expect(rows()[0]?.textContent).toContain('0.000–2.000 с')
    buttonByText(target, 'Измерить сцены исходника').click()
    await vi.waitFor(() => expect(rows()[0]?.textContent).toContain('Яркость 0.250'))
    const focus = target.querySelector<HTMLSelectElement>('fieldset label:nth-of-type(2) select')!
    focus.value = 'shot-type'
    focus.dispatchEvent(new Event('change', { bubbles: true }))
    const fps = target.querySelector<HTMLSelectElement>('fieldset label:nth-of-type(3) select')!
    fps.value = '2'
    fps.dispatchEvent(new Event('change', { bubbles: true }))
    const language = target.querySelector<HTMLSelectElement>('fieldset label:first-of-type select')!
    language.value = 'ja'
    language.dispatchEvent(new Event('change', { bubbles: true }))
    await tick()
    await vi.waitFor(() => expect(buttonByText(target, 'Описать сцену').disabled).toBe(false))
    buttonByText(target, 'Описать сцену').click()
    await vi.waitFor(() => expect(rows()[0]?.textContent).toContain('Панорама города'))
    expect(rows()[0]?.textContent).toContain('общий план · улица')

    const first = inputByLabel('Первый кадр, с')
    const second = inputByLabel('Второй кадр, с')
    first.value = '0.123456'
    first.dispatchEvent(new Event('input', { bubbles: true }))
    second.value = '1.999999'
    second.dispatchEvent(new Event('input', { bubbles: true }))
    await tick()
    buttonByText(target, 'Сравнить кадры исходника').click()
    await vi.waitFor(() => expect(target.textContent).toContain('Структурное сходство 0.7500 · движение 0.2500'))
    expect([...target.querySelectorAll('figcaption')].map(label => label.textContent)).toEqual(['0.123456 с', '1.999999 с'])

    toggle.click()
    await tick()
    expect(rows()).toHaveLength(0)
    expect(fetchMock.mock.calls.map(([path]) => path).filter(path => !path.endsWith('/descriptions'))).toEqual([
      '/api/library/video-two/shots',
      '/api/library/video-two/shots/measure',
      '/api/library/video-two/shots/describe',
      '/api/library/video-two/compare-frames',
    ])
    toggle.click()
    await vi.waitFor(() => buttonByText(target, 'Анализировать исходник'))
    buttonByText(target, 'Анализировать исходник').click()
    await vi.waitFor(() => expect(target.querySelector<HTMLSelectElement>('fieldset label:nth-of-type(2) select')?.value).toBe('shot-type'))
    expect(target.querySelector<HTMLSelectElement>('fieldset label:nth-of-type(3) select')?.value).toBe('2')
    expect(target.querySelector<HTMLSelectElement>('fieldset label:first-of-type select')?.value).toBe('ja')
  })

  it('lazy-loads same-origin thumbnails with a fixed-frame skeleton and fallback', async () => {
    component = mount(MediaLibrary, { target })
    await settle()

    const videoRow = target.querySelector('[data-library-id="video-two"]')
    if (!(videoRow instanceof HTMLElement)) throw new Error('Video row not found')
    const frame = videoRow.querySelector('.library-thumbnail')
    const image = frame?.querySelector('img')
    expect(frame?.getAttribute('data-thumbnail-state')).toBe('loading')
    expect(frame?.querySelector('.thumbnail-skeleton')).not.toBeNull()
    expect(image?.getAttribute('src')).toBe('/api/library/video-two/thumbnail')
    expect(image?.getAttribute('loading')).toBe('lazy')
    expect(image?.getAttribute('decoding')).toBe('async')
    expect(image?.getAttribute('src')).not.toBe('/files/sources/b-roll.mp4')

    image?.dispatchEvent(new Event('load'))
    await tick()
    expect(frame?.getAttribute('data-thumbnail-state')).toBe('ready')
    expect(frame?.querySelector('.thumbnail-skeleton')).toBeNull()
    expect(frame?.querySelector('img')?.classList.contains('loaded')).toBe(true)

    frame?.querySelector('img')?.dispatchEvent(new Event('error'))
    await tick()
    expect(frame?.getAttribute('data-thumbnail-state')).toBe('error')
    expect(frame?.querySelector('img')).toBeNull()
    expect(frame?.querySelector('[role="img"]')?.getAttribute('aria-label')).toContain(
      'недоступен',
    )

    const legacyInvalidId = target.querySelector('[data-library-id="voice/one"]')
    expect(legacyInvalidId?.querySelector('img')).toBeNull()
    expect(legacyInvalidId?.querySelector('[role="img"]')).not.toBeNull()
  })

  it('loads a video filmstrip only on hover or focus and scrubs by pointer and keyboard', async () => {
    component = mount(MediaLibrary, { target })
    await settle()

    const videoRow = target.querySelector('[data-library-id="video-two"]')
    const frame = videoRow?.querySelector('.library-thumbnail')
    if (!(frame instanceof HTMLElement)) throw new Error('Video thumbnail not found')
    expect(frame.getAttribute('role')).toBe('slider')
    expect(frame.tabIndex).toBe(0)
    expect(frame.getAttribute('data-filmstrip-state')).toBe('idle')
    expect(frame.querySelector('.filmstrip-sheet')).toBeNull()
    expect(target.querySelector('[src="/api/library/video-two/filmstrip"]')).toBeNull()
    expect(target.querySelector('video, audio')).toBeNull()

    frame.dispatchEvent(new Event('pointerenter'))
    await tick()
    const sheet = frame.querySelector('.filmstrip-sheet')
    if (!(sheet instanceof HTMLImageElement)) throw new Error('Filmstrip sheet not loaded')
    expect(sheet.getAttribute('src')).toBe('/api/library/video-two/filmstrip')
    expect(sheet.getAttribute('aria-hidden')).toBe('true')
    expect(frame.getAttribute('data-filmstrip-state')).toBe('loading')
    sheet.dispatchEvent(new Event('load'))
    await tick()
    expect(frame.getAttribute('data-filmstrip-state')).toBe('ready')
    expect(frame.classList.contains('filmstrip-active')).toBe(true)
    expect(frame.querySelector('img[alt^="Предпросмотр"]')).not.toBeNull()

    vi.spyOn(frame, 'getBoundingClientRect').mockReturnValue({
      x: 0,
      y: 0,
      left: 0,
      top: 0,
      right: 112,
      bottom: 63,
      width: 112,
      height: 63,
      toJSON: () => ({}),
    })
    frame.dispatchEvent(new MouseEvent('pointermove', { bubbles: true, clientX: 111 }))
    await tick()
    expect(frame.getAttribute('aria-valuenow')).toBe('7')
    expect(sheet.style.transform).toBe('translateX(-87.5%)')
    expect(frame.textContent).toContain('8/8')

    frame.dispatchEvent(new Event('pointerleave'))
    await tick()
    expect(frame.classList.contains('filmstrip-active')).toBe(false)
    expect(frame.querySelector('.filmstrip-sheet')).toBe(sheet)

    frame.focus()
    await tick()
    expect(frame.classList.contains('filmstrip-active')).toBe(true)
    frame.dispatchEvent(new KeyboardEvent('keydown', { key: 'Home', bubbles: true }))
    await tick()
    expect(frame.getAttribute('aria-valuenow')).toBe('0')
    expect(frame.getAttribute('aria-valuetext')).toContain('Кадр 1 из 8')
    frame.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true }))
    await tick()
    expect(frame.getAttribute('aria-valuenow')).toBe('1')

    sheet.dispatchEvent(new Event('error'))
    await tick()
    const fallbackFrame = videoRow?.querySelector('.library-thumbnail')
    expect(fallbackFrame?.getAttribute('role')).toBeNull()
    expect(fallbackFrame?.getAttribute('data-filmstrip-state')).toBe('idle')
    expect(fallbackFrame?.querySelector('.filmstrip-sheet')).toBeNull()
    expect(fallbackFrame?.querySelector('img[alt^="Предпросмотр"]')).not.toBeNull()

    const audioFrame = target
      .querySelector('[data-library-id="voice/one"]')
      ?.querySelector('.library-thumbnail')
    expect(audioFrame?.getAttribute('role')).toBeNull()
    audioFrame?.dispatchEvent(new Event('pointerenter'))
    await tick()
    expect(audioFrame?.querySelector('.filmstrip-sheet')).toBeNull()
  })

  it('searches all metadata fields and combines that with the favorite filter', async () => {
    component = mount(MediaLibrary, { target })
    await settle()

    const search = inputByLabel('Поиск по файлу')
    search.value = 'client audio'
    search.dispatchEvent(new Event('input', { bubbles: true }))
    await tick()
    expect([...target.querySelectorAll('[data-library-id]')].map((row) => row.getAttribute('data-library-id')))
      .toEqual(['voice/one'])

    search.value = ''
    search.dispatchEvent(new Event('input', { bubbles: true }))
    const favorites = inputByLabel('Только избранное')
    favorites.checked = true
    favorites.dispatchEvent(new Event('change', { bubbles: true }))
    await tick()
    expect(target.textContent).toContain('1 из 2')
    expect(target.querySelector('[data-library-id="video-two"]')).toBeNull()
  })

  it('persists favorite, title and ordered tags through accessible controls', async () => {
    const fetchMock = vi.fn(async (path: string, init?: RequestInit) => {
      const encodedId = path.split('/')[3] ?? ''
      const id = decodeURIComponent(encodedId)
      const current = state.library.find((entry) => entry.id === id)
      if (!current) return new Response('missing', { status: 404 })
      const patch = JSON.parse(String(init?.body)) as Partial<MediaEntry>
      return new Response(JSON.stringify({ ...current, ...patch }), {
        status: 200,
        headers: { 'content-type': 'application/json' },
      })
    })
    vi.stubGlobal('fetch', fetchMock)
    component = mount(MediaLibrary, { target })
    await settle()

    const videoRow = target.querySelector('[data-library-id="video-two"]')
    if (!(videoRow instanceof HTMLElement)) throw new Error('Video row not found')
    const favorite = videoRow.querySelector('button[aria-pressed="false"]')
    if (!(favorite instanceof HTMLButtonElement)) throw new Error('Favorite button not found')
    favorite.click()
    await vi.waitFor(() => {
      expect(state.library.find(({ id }) => id === 'video-two')?.favorite).toBe(true)
    })
    await tick()

    expect(fetchMock).toHaveBeenCalledWith(
      '/api/library/video-two/metadata',
      expect.objectContaining({ method: 'PATCH' }),
    )
    expect(JSON.parse(String((fetchMock.mock.calls[0]?.[1] as RequestInit).body))).toEqual({
      favorite: true,
    })

    buttonByText(videoRow, 'Данные').click()
    await tick()
    const form = videoRow.querySelector('form')
    if (!(form instanceof HTMLFormElement)) throw new Error('Metadata form not found')
    const title = [...form.querySelectorAll('label')]
      .find((candidate) => candidate.textContent?.includes('Название'))
      ?.querySelector('input')
    const tags = [...form.querySelectorAll('label')]
      .find((candidate) => candidate.textContent?.includes('Теги'))
      ?.querySelector('input')
    if (!(title instanceof HTMLInputElement) || !(tags instanceof HTMLInputElement)) {
      throw new Error('Metadata inputs not found')
    }
    title.value = '  Final city cut  '
    title.dispatchEvent(new Event('input', { bubbles: true }))
    tags.value = 'Approved, Exterior'
    tags.dispatchEvent(new Event('input', { bubbles: true }))
    buttonByText(form, 'Сохранить').click()
    await vi.waitFor(() => {
      expect(state.library.find(({ id }) => id === 'video-two')?.title).toBe('Final city cut')
    })
    await tick()

    expect(state.library.find(({ id }) => id === 'video-two')).toMatchObject({
      title: 'Final city cut',
      favorite: true,
      tags: ['Approved', 'Exterior'],
    })
    expect(JSON.parse(String((fetchMock.mock.calls[1]?.[1] as RequestInit).body))).toEqual({
      title: 'Final city cut',
      tags: ['Approved', 'Exterior'],
    })
    expect(videoRow.textContent).toContain('Final city cut')
    expect(videoRow.textContent).toContain('Approved')
  })

  it('opens accessible proxy controls only for a source video', async () => {
    state.capabilities = {
      schemaVersion: 1,
      toolFingerprint: 'test',
      formats: [{ id: 'mp4', label: 'MP4', available: true }],
      codecs: [{ id: 'h264', label: 'H.264', available: true }],
      filters: [],
      hardware: [],
    }
    const fetchMock = vi.fn().mockResolvedValue(new Response(JSON.stringify({
      sourceId: 'video-two',
      sourceFingerprint: 'a'.repeat(64),
      status: 'none',
      proxies: [],
      jobs: [],
    }), { status: 200 }))
    vi.stubGlobal('fetch', fetchMock)
    component = mount(MediaLibrary, { target })
    await settle()

    const videoRow = target.querySelector('[data-library-id="video-two"]')
    if (!(videoRow instanceof HTMLElement)) throw new Error('Video row not found')
    const proxyButton = buttonByText(videoRow, 'Proxy')
    expect(proxyButton.getAttribute('aria-expanded')).toBe('false')
    proxyButton.click()
    await tick()
    await vi.waitFor(() => expect(fetchMock).toHaveBeenCalledWith('/api/library/video-two/proxies', undefined))
    expect(proxyButton.getAttribute('aria-expanded')).toBe('true')
    expect(videoRow.querySelector('section[aria-label^="Proxy"]')).not.toBeNull()

    const audioRow = target.querySelector('[data-library-id="voice/one"]')
    expect(audioRow?.textContent).not.toContain('Proxy')
  })
})
