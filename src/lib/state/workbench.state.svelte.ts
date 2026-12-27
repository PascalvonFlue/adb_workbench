import type { WorkbenchView } from '#lib/types/workbench.types.ts';

const SIDEBAR_MIN_WIDTH = 240;
const SIDEBAR_MAX_WIDTH = 500;
const SIDEBAR_DEFAULT_WIDTH = 320;

const TERMINAL_MIN_HEIGHT = 120;
const TERMINAL_MAX_HEIGHT = 400;
const TERMINAL_DEFAULT_HEIGHT = 200;

function createWorkbenchState() {
	let activeView = $state<WorkbenchView>('devices');

	// Sidebar
	let sidebarVisible = $state(true);
	let sidebarWidth = $state(SIDEBAR_DEFAULT_WIDTH);

	// Terminal
	let terminalVisible = $state(true);
	let terminalHeight = $state(TERMINAL_DEFAULT_HEIGHT);
	let terminalMaximized = $state(false);

	// Navigation

	function navigate(view: WorkbenchView) {
		if (activeView === view) {
			toggleSidebar();
			return;
		}

		activeView = view;
		sidebarVisible = true;
	}

	// Sidebar

	function toggleSidebar() {
		sidebarVisible = !sidebarVisible;
	}

	function resizeSidebar(width: number) {
		sidebarWidth = Math.min(SIDEBAR_MAX_WIDTH, Math.max(SIDEBAR_MIN_WIDTH, width));
	}

	function resetSidebarWidth() {
		sidebarWidth = SIDEBAR_DEFAULT_WIDTH;
	}

	// Terminal

	function toggleTerminal() {
		terminalVisible = !terminalVisible;

		if (!terminalVisible) {
			terminalMaximized = false;
		}
	}

	function toggleTerminalMaximized() {
		terminalVisible = true;
		terminalMaximized = !terminalMaximized;
	}

	function resizeTerminal(height: number) {
		terminalHeight = Math.min(TERMINAL_MAX_HEIGHT, Math.max(TERMINAL_MIN_HEIGHT, height));
	}

	function resetTerminalHeight() {
		terminalHeight = TERMINAL_DEFAULT_HEIGHT;
	}

	return {
		get activeView() {
			return activeView;
		},

		// Sidebar

		get sidebarVisible() {
			return sidebarVisible;
		},

		get sidebarWidth() {
			return sidebarWidth;
		},

		get sidebarMinWidth() {
			return SIDEBAR_MIN_WIDTH;
		},

		get sidebarMaxWidth() {
			return SIDEBAR_MAX_WIDTH;
		},

		// Terminal

		get terminalVisible() {
			return terminalVisible;
		},

		get terminalHeight() {
			return terminalHeight;
		},

		get terminalMaximized() {
			return terminalMaximized;
		},

		get terminalMinHeight() {
			return TERMINAL_MIN_HEIGHT;
		},

		get terminalMaxHeight() {
			return TERMINAL_MAX_HEIGHT;
		},

		navigate,

		toggleSidebar,
		resizeSidebar,
		resetSidebarWidth,

		toggleTerminal,
		toggleTerminalMaximized,
		resizeTerminal,
		resetTerminalHeight
	};
}

export const workbenchState = createWorkbenchState();
