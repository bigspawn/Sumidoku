import type { ReconcileStatus } from '../../api/types';

export type ReconcileStatusKind = ReconcileStatus['status'];
export type ReconcileDisplayStatus = ReconcileStatusKind | 'cancelling';

export const RECONCILE_TERMINAL_STATUSES: ReadonlyArray<ReconcileStatusKind> = [
	'completed',
	'failed',
	'cancelled'
];

export function isReconcileRunning(status: ReconcileStatus | null | undefined): boolean {
	return status?.status === 'running';
}

export function isReconcileTerminal(status: ReconcileStatus | null | undefined): boolean {
	return !!status && RECONCILE_TERMINAL_STATUSES.includes(status.status);
}

/** Unknown status (initial fetch or load failure) conservatively blocks cache clearing */
export function isReconcileClearBlocked(status: ReconcileStatus | null | undefined): boolean {
	if (!status) return true;
	return status.status === 'running';
}

/** Stable identity of a finished run so terminal invalidations fire once per result */
export function reconcileTerminalKey(status: ReconcileStatus | null | undefined): string | null {
	if (!status || !isReconcileTerminal(status)) return null;
	return `${status.generation}:${status.status}`;
}

/**
 * Keep the newest reconcile snapshot when polls, mutations and SSE events race:
 * a higher generation always wins (even within the same wall-clock second), while
 * within one run terminal beats running, processed only moves forward, and a cancel
 * request stays sticky until terminal.
 */
export function mergeReconcileStatus(
	current: ReconcileStatus | null | undefined,
	incoming: ReconcileStatus
): ReconcileStatus {
	if (!current) return incoming;
	if (incoming.generation < current.generation) return current;
	if (incoming.generation > current.generation) return incoming;
	const curTerminal = isReconcileTerminal(current);
	const incTerminal = isReconcileTerminal(incoming);
	if (curTerminal && !incTerminal) return current;
	if (incTerminal && !curTerminal) return incoming;
	if (curTerminal && incTerminal) {
		const curFinished = current.finishedAt ?? 0;
		const incFinished = incoming.finishedAt ?? 0;
		return incFinished > curFinished ? incoming : current;
	}
	if (current.status === 'running' && incoming.status === 'idle') return current;
	if (incoming.status === 'idle') return current;
	if (incoming.processed < current.processed) return current;
	return {
		...incoming,
		processed: Math.max(current.processed, incoming.processed),
		total: incoming.total > 0 ? incoming.total : current.total,
		cancelRequested: current.cancelRequested || incoming.cancelRequested
	};
}

export function reconcileDisplayStatus(
	status: ReconcileStatus | null | undefined
): ReconcileDisplayStatus {
	if (!status) return 'idle';
	if (status.status === 'running' && status.cancelRequested) return 'cancelling';
	return status.status;
}

/** 0..1 while total is known, null while the chapter count is still pending */
export function reconcileProgressRatio(status: ReconcileStatus | null | undefined): number | null {
	if (!status || status.total <= 0) return null;
	return Math.min(1, Math.max(0, status.processed / status.total));
}

/** Live elapsed time while running, terminal duration afterwards */
export function reconcileElapsedMs(status: ReconcileStatus, nowMs: number): number {
	if (status.status === 'running') {
		if (status.startedAt === null) return 0;
		return Math.max(0, nowMs - status.startedAt * 1000);
	}
	return Math.max(0, status.durationMs ?? 0);
}

export function queueSummaryActive(summary: {
	running: boolean;
	queued: number;
	downloading: number;
	paused: number;
}): boolean {
	return summary.running || summary.queued > 0 || summary.downloading > 0 || summary.paused > 0;
}
