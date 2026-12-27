<script lang="ts">
	interface Props {
		direction: 'horizontal' | 'vertical';
		value: number;
		min: number;
		max: number;
		label: string;
		controls: string;
		inverted?: boolean;
		onResize: (value: number) => void;
		onReset: () => void;
	}

	let {
		direction,
		value,
		min,
		max,
		label,
		controls,
		inverted = false,
		onResize,
		onReset
	}: Props = $props();

	let resizing = $state(false);

	let pointerStart = 0;
	let startValue = 0;
	let activePointerId: number | null = null;

	function getPointerPosition(event: PointerEvent): number {
		return direction === 'horizontal' ? event.clientX : event.clientY;
	}

	function resize(nextValue: number) {
		onResize(Math.min(max, Math.max(min, nextValue)));
	}

	function startResize(event: PointerEvent) {
		if (event.button !== 0 || resizing) return;

		const target = event.currentTarget as HTMLElement;

		target.focus();
		target.setPointerCapture(event.pointerId);

		activePointerId = event.pointerId;
		pointerStart = getPointerPosition(event);
		startValue = value;
		resizing = true;

		event.preventDefault();
	}

	function handleResize(event: PointerEvent) {
		if (!resizing || event.pointerId !== activePointerId) return;

		const delta = getPointerPosition(event) - pointerStart;

		resize(startValue + delta * (inverted ? -1 : 1));
	}

	function stopResize(event: PointerEvent) {
		if (event.pointerId !== activePointerId) return;

		resizing = false;
		activePointerId = null;
	}

	function handleResizeKey(event: KeyboardEvent) {
		const step = 10 * (inverted ? -1 : 1);

		const decreaseKey = direction === 'horizontal' ? 'ArrowLeft' : 'ArrowUp';

		const increaseKey = direction === 'horizontal' ? 'ArrowRight' : 'ArrowDown';

		switch (event.key) {
			case decreaseKey:
				resize(value - step);
				break;

			case increaseKey:
				resize(value + step);
				break;

			case 'Home':
				resize(min);
				break;

			case 'End':
				resize(max);
				break;

			default:
				return;
		}

		event.preventDefault();
	}
</script>

<!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions (Interactive window splitter following the WAI-ARIA window splitter pattern) -->
<div
	role="separator"
	tabindex="0"
	aria-label={label}
	aria-controls={controls}
	aria-orientation={direction === 'horizontal' ? 'vertical' : 'horizontal'}
	aria-valuemin={min}
	aria-valuemax={max}
	aria-valuenow={value}
	aria-valuetext={`${value} pixels`}
	class="shrink-0 touch-none select-none
		hover:bg-primary-500 focus-visible:bg-primary-500
		{direction === 'horizontal' ? 'w-1 cursor-col-resize' : 'h-1 cursor-row-resize'}
		{resizing ? 'bg-primary-500' : 'bg-surface-200-800'}"
	onpointerdown={startResize}
	onpointermove={handleResize}
	onpointerup={stopResize}
	onpointercancel={stopResize}
	onlostpointercapture={stopResize}
	onkeydown={handleResizeKey}
	ondblclick={onReset}
></div>
