import { execFile } from 'node:child_process'
import { promisify } from 'node:util'
import { expect, test } from '@playwright/test'

const run = promisify(execFile)

test('consolidates two live clips into one baked video with one Undo', async ({
  page,
  request,
}) => {
  test.setTimeout(120000)
  const registered = await request.post('/api/auth/register', {
    data: {
      username: 'consolidation-live-owner',
      password: 'public-browser-test-password',
    },
  })
  expect(registered.status()).toBe(201)
  const { token } = await registered.json(),
    headers = { Authorization: `Bearer ${token}` }
  const spaceResponse = await request.post('/api/spaces', {
    headers,
    data: { name: 'Consolidation live' },
  })
  expect(spaceResponse.status()).toBe(201)
  const space = await spaceResponse.json()
  const movie = await run(
    'ffmpeg',
    [
      '-nostdin',
      '-v',
      'error',
      '-f',
      'lavfi',
      '-i',
      'color=red:s=16x8:r=25:d=1',
      '-c:v',
      'ffv1',
      '-f',
      'matroska',
      'pipe:1',
    ],
    { encoding: 'buffer', timeout: 30000 },
  )
  const upload = await request.post('/api/upload', {
    headers,
    multipart: {
      file: {
        name: 'consolidation-live.mkv',
        mimeType: 'video/x-matroska',
        buffer: movie.stdout,
      },
    },
  })
  expect(upload.ok(), await upload.text()).toBe(true)
  const { id } = await upload.json()
  const constant = (value: number) => ({ mode: 'constant', value }),
    transform = {
      x: constant(0),
      y: constant(0),
      scaleX: constant(1),
      scaleY: constant(1),
      rotationDegrees: constant(0),
      anchorX: 0.5,
      anchorY: 0.5,
    }
  const clip = (clipId: string, start: number) => ({
    id: clipId,
    sourceId: id,
    enabled: true,
    placement: {
      timelineStartTick: start,
      sourceInTick: 0,
      sourceOutTick: 80000,
      speed: 1,
    },
    transform,
    opacity: constant(1),
    blendMode: 'normal',
  })
  const document = {
    schemaVersion: 1,
    root: 'root',
    compositions: {
      root: {
        content: {
          schemaVersion: 1,
          timeBase: 1000000,
          canvas: {
            width: 16,
            height: 8,
            fpsMilli: 25000,
            background: { red: 0, green: 0, blue: 0, alpha: 1 },
          },
          sources: {
            [id]: {
              id,
              kind: 'video',
              durationTicks: 1000000,
              width: 16,
              height: 8,
              hasAudio: false,
            },
          },
          tracks: [
            {
              kind: 'video',
              id: 'videos',
              name: 'Video',
              hidden: false,
              locked: false,
              transitions: [],
              clips: [clip('first', 40000), clip('last', 200000)],
            },
          ],
        },
        instances: [],
      },
    },
  }
  const created = await request.post('/api/composition-projects', {
    headers,
    data: {
      schemaVersion: 2,
      mode: 'composition',
      spaceId: space.id,
      name: 'Consolidate live',
      document,
    },
  })
  expect(created.status(), await created.text()).toBe(201)
  const saved = await created.json()
  const errors: string[] = []
  page.on('pageerror', (error) => errors.push(error.message))
  await page.addInitScript(
    (value) =>
      localStorage.setItem(
        'video-kadr.live-concat-consolidation:' + value.saved.id,
        JSON.stringify(value),
      ),
    { token, saved },
  )
  await page.goto(
    '/e2e/fixtures/live-concat-consolidation.html?project=' + saved.id,
  )
  const button = page.getByRole('button', {
    name: 'Собрать клипы в видео',
    exact: true,
  })
  await expect(button).toBeVisible()
  await expect(button).toBeDisabled()
  await page.locator('[data-clip-id="first"]').check()
  await page.locator('[data-clip-id="last"]').check()
  await expect(button).toBeEnabled()
  const bakedResponse = page.waitForResponse(
    (response) =>
      new URL(response.url()).pathname === '/api/upload' &&
      response.request().method() === 'POST',
    { timeout: 90000 },
  )
  const clips = () =>
    page.evaluate(() => {
      const project = JSON.parse(
        window.document.querySelector('[aria-label="Consolidation document"]')!
          .textContent!,
      ).compositions.root.content
      return project.tracks[0].clips as Array<{
        id: string
        sourceId: string
        placement: { timelineStartTick: number }
      }>
    })
  const originalClips = await clips()
  await button.click()
  await expect
    .poll(async () => (await clips()).length, { timeout: 90000 })
    .toBe(1)
  const [survivor] = await clips()
  expect(survivor!.id).toBe('first')
  expect(survivor!.sourceId).not.toBe(id)
  expect(survivor!.placement.timelineStartTick).toBe(40000)
  await expect(page.getByLabel('Consolidation history')).toHaveText('1')
  await expect(page.getByLabel('Consolidation error')).toHaveText('')
  const response = await bakedResponse
  expect(response.ok(), await response.text()).toBe(true)
  const baked = await response.json()
  expect(baked).toMatchObject({ mediaType: 'video', width: 16, height: 8 })
  expect(survivor!.sourceId).toBe(baked.id)
  expect(baked.duration).toBeGreaterThanOrEqual(0.2)
  await page
    .getByRole('button', { name: 'Consolidation undo', exact: true })
    .click()
  await expect.poll(clips).toEqual(originalClips)
  await page
    .getByRole('button', { name: 'Consolidation redo', exact: true })
    .click()
  await expect.poll(clips).toEqual([survivor])
  expect(errors).toEqual([])
})
