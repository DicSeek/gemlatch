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
