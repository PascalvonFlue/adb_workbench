// @vitest-environment jsdom
import { fireEvent, render, screen } from '@testing-library/svelte';
import { expect, test } from 'vitest';
import RunesSmoke from './fixtures/RunesSmoke.svelte';

test('compiles Svelte 5 runes, updates rendered content, and cleans up', async () => {
	let unmounted = false;
	const view = render(RunesSmoke, { onUnmount: () => (unmounted = true) });
	try {
		const button = screen.getByRole('button', { name: 'Count: 0' });
		expect(button).toBeTruthy();
		await fireEvent.click(button);
		expect(screen.getByRole('button', { name: 'Count: 1' })).toBeTruthy();
	} finally {
		view.unmount();
	}
	expect(unmounted).toBe(true);
});
