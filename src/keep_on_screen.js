// Executed by KWin, because Wayland clients cannot read or set their window position.
// The launcher supplies appPid for this instance only.
function keepOnScreen(window) {
    if (window.pid !== appPid || window.resourceClass !== "legion-monitor" ||
        !window.normalWindow || !window.moveable || window.fullScreen ||
        window.maximizeMode || window.tile || window.move || window.resize) {
        return;
    }

    const frame = window.frameGeometry;
    if (workspace.screens.some(screen => {
        const area = screen.geometry;
        return frame.x >= area.x && frame.y >= area.y &&
            frame.x + frame.width <= area.x + area.width &&
            frame.y + frame.height <= area.y + area.height;
    })) {
        return;
    }

    const area = workspace.clientArea(KWin.MaximizeArea, window);
    if (area.width <= 0 || area.height <= 0) {
        return;
    }

    // If the window is too big to fit, keep its top/left edge accessible.
    const x = area.x + Math.max(0, Math.min(frame.x - area.x, area.width - frame.width));
    const y = area.y + Math.max(0, Math.min(frame.y - area.y, area.height - frame.height));
    if (x !== frame.x || y !== frame.y) {
        window.frameGeometry = { x, y, width: frame.width, height: frame.height };
    }
}

// Output renegotiation can restore a stale window position after the screen
// event, even when the final desktop bounds match the original ones. Recheck
// the actual frame for three seconds after the last output change, not at idle.
const settle = new QTimer();
settle.interval = 150;
let checksLeft = 0;
settle.timeout.connect(() => {
    if (workspace.screens.length > 0) {
        workspace.windowList().forEach(keepOnScreen);
    }
    if (--checksLeft === 0) {
        settle.stop();
    }
});
function scheduleRecovery() {
    checksLeft = 20;
    settle.start();
}
workspace.screensChanged.connect(scheduleRecovery);
workspace.virtualScreenGeometryChanged.connect(scheduleRecovery);
