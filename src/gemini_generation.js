function hasResponseStopControl(doc, selectors, isVisible) {
    const unrelated = 'bard-sidenav,side-navigation-content,nav,[role="navigation"],conversation-list,[data-test-id="all-conversations"],user-query';
    for (const selector of selectors || []) {
        for (const control of doc.querySelectorAll(selector)) {
            if (!isVisible(control) || control.closest('[hidden]') || control.closest(unrelated)) continue;
            // Gemini can disable Stop during a transition. Its presence still
            // means we cannot prove the current reply is idle.
            return true;
        }
    }
    return false;
}

function responseActivity(doc, location, selectors, isVisible) {
    const hidden = '[hidden],[aria-hidden="true"],[inert]';
    const shown = element => isVisible(element) && !element.closest(hidden);
    const sidebar = 'bard-sidenav,side-navigation-content,nav,[role="navigation"],conversation-list,[data-test-id="all-conversations"]';
    const rowSelector = '[data-test-id="conversation"],[data-test-id="conversation-link"],.conversation';
    const chatPath = url => url.pathname.replace(/\/$/, '');
    const sameChat = link => {
        try {
            const url = new URL(link.getAttribute('href'), location.href);
            return url.origin === location.origin && chatPath(url) === chatPath(location);
        } catch {
            return false;
        }
    };
    const rows = new Set();
    if (/^\/(?:u\/\d+\/)?app\/[^/]+\/?$/.test(location.pathname)) {
        for (const link of doc.querySelectorAll('a[href]')) {
            if (link.closest(sidebar) && shown(link) && sameChat(link)) {
                const row = link.closest(rowSelector);
                rows.add(row?.closest(sidebar) ? row : link);
            }
        }
    }
    const busySelector = 'mat-progress-spinner,mat-spinner,gem-progress-spinner,[role="progressbar"],[data-test-id="conversation-spinner"],[aria-busy="true"]';
    const sidebarGenerating = rows.size === 0 ? null : Array.from(rows).some(row =>
        row.matches(busySelector) || Array.from(row.querySelectorAll(busySelector)).some(shown));
    const message = 'user-query,message-content,model-response,[data-test-id="user-query"]';
    const controls = 'remy-plan-pill,[data-test-id="task-status"],[data-test-id="task-completion-status"]';
    const text = node => (node.innerText || node.getAttribute('aria-label') || '').trim().replace(/\s+/g, ' ');
    const turnComplete = Array.from(doc.querySelectorAll(controls)).some(control =>
        shown(control) && !control.closest(message) && !control.closest(sidebar)
        && /^(?:complete|completed|已完成|完成|已完結)$/i.test(text(control)));
    const toolLimit = Array.from(doc.querySelectorAll('[data-test-id="tool-call-limit"],[role="alert"],[role="status"]')).some(control =>
        shown(control) && !control.closest(message) && !control.closest(sidebar)
        && /(?:tool(?: call| use| invocation) limit|maximum number of tool calls|工具(?:调用|使用)(?:次数)?(?:已达|已到|达到)?上限|工具(?:呼叫|使用)(?:次數)?(?:已達|達到)?上限)/i.test(text(control)));
    return {
        stop_visible: hasResponseStopControl(doc, selectors, isVisible),
        sidebar_generating: sidebarGenerating,
        turn_complete: turnComplete,
        tool_limit: toolLimit,
    };
}
