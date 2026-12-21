import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';

const source = readFileSync(new URL('../src/gemini_notifications.js', import.meta.url), 'utf8');
const read = runInNewContext(`${source}\nreadGeminiNotifications`, { URL, setTimeout, clearTimeout });
const chat = new URL('https://gemini.google.com/app/current?hl=en');
const task = 't_abcd';
const browser = data => ({ getRegistration: async () => ({ getNotifications: async () => data }) });

test('only associates notifications carrying the exact task ID or original chat URL', async () => {
    assert.equal(await read(chat, browser([{ data: { task_id: task } }]), 'granted', task), 'matched');
    assert.equal(await read(chat, browser([{ data: { url: '/app/current?hl=zh' } }]), 'granted', task), 'matched');
    assert.equal(await read(chat, browser([{ data: { task_id: task, url: '/app/other' } }]), 'granted', task), 'none');
    assert.equal(await read(chat, browser([{ data: { task_id: 't_other', url: '/app/current' } }]), 'granted', task), 'none');
    assert.equal(await read(chat, browser([{ data: { url: 'https://example.com/app/current' } }]), 'granted', task), 'none');
    assert.equal(await read(chat, browser([{ title: 'Task complete', body: task }]), 'granted', task), 'unlinked');
});

test('permission, missing registrations and failures preserve DOM polling', async () => {
    const unused = { getRegistration: () => assert.fail('must respect site permission') };
    assert.equal(await read(chat, unused, 'default', task), 'permission_required');
    assert.equal(await read(chat, unused, 'denied', task), 'permission_denied');
    assert.equal(await read(chat, { getRegistration: async () => undefined }, 'granted', task), 'unavailable');
    assert.equal(await read(chat, null, 'granted', task), 'unavailable');
    assert.equal(await read(chat, browser([]), 'granted', task), 'none');
    assert.equal(await read(chat, { getRegistration: () => new Promise(() => {}) }, 'granted', task), 'unavailable');
});
