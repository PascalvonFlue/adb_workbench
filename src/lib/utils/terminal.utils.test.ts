import { expect, test } from 'vitest';
import { buildManagedAdbCommand } from '#lib/utils/terminal.utils.ts';

test('transforms TypeScript and resolves the project alias', () => {
	expect(buildManagedAdbCommand('devices -l')).toBe('adb devices -l');
});
