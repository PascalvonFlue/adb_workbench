<script lang="ts">
	interface Props {
		value: string;
		prefix?: string;
		prefixIdentity?: string | null;
		prefixIdentityAriaLabel?: string | null;
		prefixTitle?: string;
		ariaLabel: string;
		placeholder: string;
		actionLabel: string;
		actionKind?: 'submit' | 'button';
		actionDisabled?: boolean;
		actionTone?: 'primary' | 'error';
		disabled: boolean;
		keepFocusOnSubmit?: boolean;
		onValueChange: (value: string) => void;
		onSubmit: () => boolean | void;
		onAction?: () => void;
		onKeydown?: (event: KeyboardEvent) => void;
	}
	let {
		value,
		prefix,
		prefixIdentity = null,
		prefixIdentityAriaLabel = null,
		prefixTitle,
		ariaLabel,
		placeholder,
		actionLabel,
		actionKind = 'submit',
		actionDisabled,
		actionTone = 'primary',
		disabled,
		keepFocusOnSubmit = false,
		onValueChange,
		onSubmit,
		onAction,
		onKeydown
	}: Props = $props();
	let inputElement = $state<HTMLInputElement | null>(null);

	function submit(event: SubmitEvent) {
		event.preventDefault();
		if (disabled || actionKind !== 'submit' || !value.trim()) return;
		const accepted = onSubmit();
		if (keepFocusOnSubmit && accepted !== false) inputElement?.focus();
	}
</script>

<form class="flex min-w-0 items-center gap-1.5" onsubmit={submit}>
	<div
		class="input flex min-w-0 flex-1 items-center gap-1.5 focus-within:ring-primary-500"
		title={prefixTitle}
	>
		{#if prefix}<span class="shrink-0 font-mono font-semibold text-primary-500" aria-hidden="true">
				{prefix}
			</span>{/if}
		{#if prefixIdentity}<span
				class="max-w-24 shrink truncate font-mono text-primary-500 sm:max-w-40"
				title={prefixIdentity}
				aria-label={prefixIdentityAriaLabel ?? undefined}
			>
				{prefixIdentity}
			</span>{/if}
		<input
			bind:this={inputElement}
			{value}
			oninput={(event) => onValueChange(event.currentTarget.value)}
			onkeydown={onKeydown}
			class="min-w-0 flex-1 input-ghost font-mono focus:outline-none"
			aria-label={ariaLabel}
			{placeholder}
			{disabled}
			autocomplete="off"
			spellcheck="false"
		/>
	</div>
	<button
		type={actionKind === 'submit' ? 'submit' : 'button'}
		class="{actionTone === 'error'
			? 'preset-tonal-error'
			: 'preset-filled-primary'} btn shrink-0 btn-sm"
		disabled={actionKind === 'submit' ? disabled || !value.trim() : (actionDisabled ?? disabled)}
		onclick={actionKind === 'button' ? onAction : undefined}
	>
		{actionLabel}
	</button>
</form>
