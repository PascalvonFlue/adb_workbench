<script lang="ts">
	import { Portal, Toast } from '@skeletonlabs/skeleton-svelte';
	import { CheckCircle2, Info, TriangleAlert, X, XCircle } from 'lucide-svelte';
	import { appToaster } from '#lib/utils/toastUtil.ts';
</script>

<Portal>
	<Toast.Group toaster={appToaster} class="pointer-events-none flex flex-col gap-2">
		{#snippet children(toast)}
			<Toast
				{toast}
				class="pointer-events-auto flex w-[min(30rem,calc(100vw-2rem))] max-w-full items-start gap-3 card rounded-container border border-surface-300-700 preset-filled-surface-100-900 p-3 shadow-lg"
			>
				<span class="mt-0.5 shrink-0" aria-hidden="true">
					{#if toast.type === 'success'}<CheckCircle2 size={18} class="text-success-600-400" />
					{:else if toast.type === 'warning'}<TriangleAlert
							size={18}
							class="text-warning-700-300"
						/>
					{:else if toast.type === 'info'}<Info size={18} class="text-primary-600-400" />
					{:else}<XCircle size={18} class="text-error-700-300" />{/if}
				</span>
				<Toast.Message class="min-w-0 flex-1">
					<Toast.Title class="font-semibold">{toast.title}</Toast.Title>
					{#if toast.description}<Toast.Description class="mt-1 text-sm break-words opacity-80">
							{toast.description}
						</Toast.Description>{/if}
				</Toast.Message>
				<Toast.CloseTrigger
					class="preset-ghost-surface btn-icon btn-icon-sm"
					aria-label="Dismiss notification"
				>
					<X size={16} />
				</Toast.CloseTrigger>
			</Toast>
		{/snippet}
	</Toast.Group>
</Portal>
