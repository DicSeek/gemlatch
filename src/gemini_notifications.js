async function readGeminiNotifications(location, serviceWorker, permission, taskId, resultMarker) {
    if (location.origin !== 'https://gemini.google.com' || !serviceWorker || !permission) return 'unavailable';
    if (permission === 'denied') return 'permission_denied';
    if (permission !== 'granted') return 'permission_required';
    let timer;
    try {
        const visible = async () => {
            const registration = await serviceWorker.getRegistration(location.href);
            if (!registration?.getNotifications) return 'unavailable';
            const notifications = await registration.getNotifications();
            let unlinked = false;
            for (const { data, body } of notifications) {
                const id = data?.taskId ?? data?.task_id;
                const url = data?.chatUrl ?? data?.chat_url ?? data?.url;
                if (id != null && id !== taskId) continue;
                if (url != null) {
                    let candidate;
                    try { candidate = new URL(url, location.href); } catch { continue; }
                    if (candidate.origin !== location.origin
                        || candidate.pathname.replace(/\/$/, '') !== location.pathname.replace(/\/$/, '')) continue;
                }
                if (id === taskId
                    || (resultMarker && typeof body === 'string' && body.trimStart().startsWith(resultMarker))) {
                    return 'matched';
                }
                // A reused conversation can contain notifications from an earlier task.
                unlinked = true;
            }
            return unlinked ? 'unlinked' : 'none';
        };
        return await Promise.race([
            visible(),
            new Promise(resolve => { timer = setTimeout(() => resolve('unavailable'), 350); }),
        ]);
    } catch {
        return 'unavailable';
    } finally {
        clearTimeout(timer);
    }
}
