const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '..', 'src', 'gemini_probe.js'), 'utf8');
const { hasVisibleApprovalCard, exactApprovalCard, replyFingerprint, lastTaskPromptId } = vm.runInNewContext(
    `${source}\n({ hasVisibleApprovalCard, exactApprovalCard, replyFingerprint, lastTaskPromptId })`,
    { crypto: require("node:crypto").webcrypto },
);

class Element {
    constructor(tag, attrs, text, children) {
        this.tag = tag;
        this.attrs = attrs;
        this.innerText = text;
        this.children = children;
        for (const child of children) child.parentElement = this;
    }

    getAttribute(name) {
        return this.attrs[name] ?? null;
    }

    matches(selectors) {
        return selectors.split(',').some(selector => {
            const match = /^([\w-]+)?(?:\.([\w-]+))?(?:\[([\w-]+)(?:(\*?=)"([^"]*)")?\])?$/.exec(selector);
            assert.ok(match, `unsupported fixture selector ${selector}`);
            const [, tag, cls, attr, op, value] = match;
            if (tag && this.tag !== tag) return false;
            if (cls && !this.attrs.class?.split(/\s+/).includes(cls)) return false;
            if (!attr) return true;
            const actual = this.getAttribute(attr);
            if (actual === null) return false;
            if (op === '=') return actual === value;
            if (op === '*=') return actual.includes(value);
            return true;
        });
    }

    closest(selectors) {
        if (this.matches(selectors)) return this;
        return this.parentElement?.closest(selectors) ?? null;
    }

    querySelectorAll(selectors) {
        return this.children.flatMap(child => [
            ...(child.matches(selectors) ? [child] : []),
            ...child.querySelectorAll(selectors),
        ]);
    }
}

const node = (tag, attrs = {}, text = '', ...children) => new Element(tag, attrs, text, children);
const button = text => node('button', {}, text);
const card = (...children) => node('div', { role: 'alertdialog' }, '', ...children);
const group = (...children) => node('div', { class: 'card-actions' }, '', ...children);
const wrap = child => node('div', {}, '', child);
const heading = text => node('h2', {}, text, node('span', {}, text));
const selectors = ['button[aria-label*="Allow"]', 'button[aria-label*="允许"]', 'button[data-test-id*="allow"]'];
const visible = el => el.getAttribute('class') !== 'invisible';
const inlineV2Card = (disabledAttrs = {}) => node(
    'remy-confirmation-card-v2',
    { class: 'collapsible draft-approval' },
    '',
    node(
        'gem-banner',
        { class: 'remy-confirmation-card-v2 variant-overlay' },
        '',
        node(
            'div',
            { class: 'button-row' },
            '',
            node(
                'div',
                { class: 'button-group' },
                '',
                node('gem-button', disabledAttrs, '', node('button', disabledAttrs, "Don't allow")),
                node('gem-button', disabledAttrs, '', node('button', disabledAttrs, 'Allow once')),
                node('gem-button', disabledAttrs, '', node('button', disabledAttrs, 'Always allow')),
            ),
        ),
    ),
);
const fixtures = [
    ['English waiting title in a visible card', true, card(heading('Waiting for your input'))],
    ['Straight apostrophe', true, wrap(group(button('Allow once'), button("Don't allow")))],
    ['Curly apostrophe', true, card(button('Allow'), button('Don’t allow'))],
    ['Deny and controls in separate wrappers within a card', true, card(wrap(button('Allow')), wrap(button('Deny')))],
    ['Shared action group', true, group(wrap(button('Allow once')), wrap(button('Deny')))],
    ['Simplified Chinese', true, card(button('仅允许这一次'), button('不允许'))],
    ['Traditional Chinese', true, card(button('允許這次'), button('拒絕'))],
    ['Localized waiting title', true, card(heading('等待您的輸入'))],
    ['Accessible labels and role buttons', true, group(
        node('div', { role: 'button', 'aria-label': 'Allow once' }),
        node('div', { role: 'button', 'aria-label': 'Don’t allow' }),
    )],
    ['Hidden card with visible descendants in the fixture', false, node('div', { role: 'dialog', hidden: '' }, '',
        heading('Waiting for your input'), button('Allow'), button('Deny'),
    )],
    ['Hidden waiting title', false, card(node('h2', { class: 'invisible' }, 'Waiting for your input'))],
    ['Assistant prose about a card', false, node('message-content', {}, '',
        card(heading('Waiting for your input'), button('Allow'), button('Deny')),
    )],
    ['Active inline remy-confirmation-card-v2 inside message-content', true, node('message-content', {}, '',
        inlineV2Card(),
    )],
    ['Expired disabled remy-confirmation-card-v2 inside message-content', false, node('message-content', {}, '',
        inlineV2Card({ disabled: 'true', 'aria-disabled': 'true' }),
    )],
    ['Expired aria-disabled controls inside card', false, card(
        heading('Waiting for your input'),
        node('button', { 'aria-disabled': 'true' }, 'Allow once'),
        node('button', { 'aria-disabled': 'true' }, "Don't allow"),
    )],
    ['Inline v2 card inside user-query ignored', false, node('user-query', {}, '',
        inlineV2Card(),
    )],
    ['Unrelated Allow-named control', false, node('button', { 'aria-label': 'Allow notifications' })],
    ['Allow and Deny in separate regions', false, node('main', {}, '', wrap(button('Allow')), wrap(button('Deny')))],
];

for (const [name, expected, region] of fixtures) {
    assert.equal(hasVisibleApprovalCard(node('body', {}, '', region), selectors, visible), expected, name);
}

const prompt = node('remy-confirmation-card-v2', {}, 'Let Gemini use shell exec?\nFixture worktree',
    button("Don't allow"), button('Allow once'), button('Always allow'));
const approvalPage = node('body', {}, '', prompt);
const pending = exactApprovalCard(approvalPage, visible);
assert.equal(pending.details.tool, 'shell_exec');
assert.equal(pending.details.visible_scope, 'Fixture worktree');
assert.deepEqual(Array.from(pending.details.options), ['deny', 'allow_once', 'always_allow']);
assert.equal(exactApprovalCard(approvalPage, visible).details.card_id, pending.details.card_id);
prompt.innerText = 'Let Gemini use shell exec?\nDifferent worktree';
assert.notEqual(exactApprovalCard(approvalPage, visible).details.card_id, pending.details.card_id);
prompt.innerText = 'Let Gemini use shell exec?\nYou said Allow once';
assert.equal(exactApprovalCard(approvalPage, visible), null);
assert.equal(hasVisibleApprovalCard(approvalPage, selectors, visible), false);
prompt.innerText = "Let Gemini use shell exec?\nYou said Don't allow";
assert.equal(hasVisibleApprovalCard(approvalPage, selectors, visible), false);

const localized = node('remy-confirmation-card-v2', {}, '哈基米\n要允许 Gemini 使用“safe patch”吗？\n测试工作区',
    button('不允许'), button('允许一次'), button('始终允许'));
const localizedPage = node('body', {}, '', localized);
const localCard = exactApprovalCard(localizedPage, visible);
assert.equal(localCard.details.app, '哈基米');
assert.equal(localCard.details.tool, 'safe_patch');
assert.deepEqual(Array.from(localCard.details.options), ['deny', 'allow_once', 'always_allow']);
localized.innerText = localized.innerText.replace('哈基米', '另一个应用');
assert.notEqual(exactApprovalCard(localizedPage, visible).details.card_id, localCard.details.card_id);
const generic = node('div', {role: 'dialog'}, localized.innerText,
    button('不允许'), button('允许一次'), button('始终允许'));
assert.equal(exactApprovalCard(node('body', {}, '', generic), visible).details.app, null);

const tail = 'x'.repeat(240);
const before = `earlier text 1${tail}`;
const after = `earlier text 2${tail}`;
assert.equal(before.length, after.length);
assert.equal(before.slice(-240), after.slice(-240));
assert.notEqual(replyFingerprint(before), replyFingerprint(after));
assert.equal(replyFingerprint(before), replyFingerprint(before));
const replyHelpers = vm.runInNewContext(source + '\n({ readReplyText, collectReplyNodes })');
const nonce = 'aabbcc1234';
const complete = '[[[GL_RESULT_' + nonce + ']]]\nFull result\n[[[END_GL_RESULT_' + nonce + ']]]';
for (const rendered of ['', '   ', '[[[GL_RESULT_' + nonce + ']]]\nFu', '[[[GL_RE']) {
    assert.equal(replyHelpers.readReplyText({ innerText: rendered, textContent: complete }), complete);
}
assert.equal(replyHelpers.readReplyText({ innerText: 'Formatted\nreply', textContent: 'Formattedreply' }), 'Formatted\nreply');
assert.equal(replyHelpers.readReplyText(undefined), '');
const oldReply = { nodeType: 1, innerText: 'Old reply', textContent: 'Old reply' };
const hiddenReply = { nodeType: 1, innerText: '', textContent: complete };
const replyDocument = { querySelectorAll: selector => selector === 'message-content' ? [oldReply, hiddenReply] : [] };
const replyNodes = replyHelpers.collectReplyNodes(replyDocument, ['message-content', 'model-response']);
assert.equal(replyNodes.length, 2);
assert.equal(replyHelpers.readReplyText(replyNodes.at(-1)), complete);
assert.equal(replyHelpers.collectReplyNodes({ querySelectorAll: () => [true, null, 'not a node'] }, ['message-content']).length, 0);
console.log(`${fixtures.length} approval-card fixtures and full-reply fingerprint passed`);

const generationSource = fs.readFileSync(path.join(__dirname, '..', 'src', 'gemini_generation.js'), 'utf8');
const hasResponseStopControl = vm.runInNewContext(generationSource + '\nhasResponseStopControl');
const stopSelectors = [
    'button[aria-label*="Stop"]',
    'button[aria-label*="停止"]',
    'button[data-test-id="stop-button"]',
    'button.stop-button',
];
const generationFixtures = [
    [true, node('button', { 'aria-label': 'Stop response' })],
    [true, node('button', { 'aria-label': 'Stop response', disabled: '' })],
    [true, node('button', { 'aria-label': '停止生成', 'aria-disabled': 'true' })],
    [true, node('button', { 'data-test-id': 'stop-button' })],
    [false, node('button', { 'aria-label': 'Stop response', class: 'invisible' })],
    [false, node('div', { hidden: '' }, '', node('button', { 'aria-label': 'Stop response' }))],
    [false, node('nav', {}, '', node('button', { 'aria-label': 'Stop notifications' }))],
    [false, node('user-query', {}, '', node('button', { 'aria-label': 'Stop audio', disabled: '' }))],
];
for (const [expected, control] of generationFixtures) {
    assert.equal(hasResponseStopControl(wrap(control), stopSelectors, visible), expected);
}
console.log(`${generationFixtures.length} response-generation fixtures passed`);

const readActivity = vm.runInNewContext(generationSource + '\nresponseActivity', { URL });
const chat = new URL('https://gemini.google.com/app/current?hl=en');
const currentChat = (...children) => node('a', { href: '/app/current?hl=zh-CN' }, '', ...children);
const sidebar = (...children) => node('nav', {}, '', ...children);
const activity = (...children) => readActivity(node('body', {}, '', ...children), chat, stopSelectors, visible);
const otherChat = node('a', { href: '/app/other' }, '', node('mat-spinner'));
assert.equal(activity(sidebar(currentChat(), otherChat)).sidebar_generating, false);
assert.equal(activity(sidebar(currentChat(node('mat-spinner')), otherChat)).sidebar_generating, true);
assert.equal(activity(sidebar(currentChat(node('mat-spinner', { 'aria-hidden': 'true' })), otherChat)).sidebar_generating, false);
assert.equal(activity(sidebar(otherChat)).sidebar_generating, null);
assert.equal(activity(node('button', { 'aria-label': 'Stop response' })).stop_visible, true);
assert.equal(activity(node('remy-plan-pill', {}, 'Complete')).turn_complete, true);
assert.equal(activity(node('message-content', {}, '', node('remy-plan-pill', {}, 'Complete'))).turn_complete, false);
assert.equal(activity(node('div', { role: 'alert' }, 'Maximum number of tool calls reached')).tool_limit, true);
assert.equal(activity(node('div', { role: 'status' }, '工具调用次数已达上限')).tool_limit, true);
assert.equal(activity(node('div', { role: 'alert' }, 'Daily model limit reached')).tool_limit, false);
console.log('Exact sidebar, task completion, and tool-limit fixtures passed');

const taskTurn = node('user-query', {}, 'task_id="t_abcd"');
const allowEcho = node('user-query', {}, 'You said Always allow',
    node('span', { class: 'query-text-line' }, 'Always allow'));
const approvalTurn = node('div', { class: 'conversation-container' },
    '', taskTurn, inlineV2Card({ 'aria-disabled': 'true' }));
const echoTurn = node('div', { class: 'conversation-container' }, '', allowEcho);
echoTurn.previousElementSibling = approvalTurn;
assert.equal(lastTaskPromptId([taskTurn, allowEcho]), 't_abcd');
const followup = node('user-query', {}, 'Please keep this conversation',
    node('span', { class: 'query-text-line' }, 'Please keep this conversation'));
node('div', { class: 'conversation-container' }, '', followup).previousElementSibling = echoTurn;
assert.equal(lastTaskPromptId([taskTurn, allowEcho, followup]), null);
echoTurn.previousElementSibling = node('div', { class: 'conversation-container' }, '', inlineV2Card());
assert.equal(lastTaskPromptId([taskTurn, allowEcho]), null);
console.log('Answered approval history fixtures passed');
