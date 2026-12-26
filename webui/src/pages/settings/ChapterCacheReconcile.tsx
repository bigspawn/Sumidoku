import { useEffect, useState } from 'react';
import { Link } from 'react-router-dom';
import { useTranslation } from 'react-i18next';
import {
	useCancelChapterCacheReconcile,
	useChapterCacheReconcileStatus,
	useDownloadQueueSummary,
	useTriggerChapterCacheReconcile
} from '../../api/hooks';
import type { ReconcileStatus } from '../../api/types';
import { Button, Chip, ProgressBar, Skeleton } from '../../components';
import type { ChipColor } from '../../components';
import { formatDuration, relativeTime } from '../../lib/format';
import {
	isReconcileRunning,
	isReconcileTerminal,
	queueSummaryActive,
	reconcileDisplayStatus,
	reconcileElapsedMs,
	reconcileProgressRatio
} from './chapterCacheReconcileModel';
import type { ReconcileDisplayStatus } from './chapterCacheReconcileModel';

const STATUS_META: Record<ReconcileDisplayStatus, { key: string; color: ChipColor }> = {
	idle: { key: 'settings.chapterCacheReconcileStatusIdle', color: 'default' },
	running: { key: 'settings.chapterCacheReconcileStatusRunning', color: 'accent' },
	cancelling: { key: 'settings.chapterCacheReconcileStatusCancelling', color: 'warning' },
	completed: { key: 'settings.chapterCacheReconcileStatusCompleted', color: 'success' },
	failed: { key: 'settings.chapterCacheReconcileStatusFailed', color: 'danger' },
	cancelled: { key: 'settings.chapterCacheReconcileStatusCancelled', color: 'warning' }
};

function DownloadQueueSummary({ reconciling }: { reconciling: boolean }) {
	const { t } = useTranslation();
	const summary = useDownloadQueueSummary();
	const data = summary.data;
	if (!data) return null;
	const active = queueSummaryActive(data);
	if (!active && data.error === 0) return null;
	return (
		<div className="settings-reconcile__queue" data-testid="download-queue-summary">
			<div className="settings-reconcile__queue-body">
				<span className="settings-reconcile__queue-title">
					{t('settings.chapterCacheQueueTitle')}
				</span>
				<span className="settings-reconcile__meta">
					{t('settings.chapterCacheQueueCounts', {
						queued: data.queued,
						downloading: data.downloading,
						paused: data.paused,
						failed: data.error,
						finished: data.finished
					})}
				</span>
				{reconciling && active && (
					<span className="settings-reconcile__hint">
						{t('settings.chapterCacheQueueWaiting')}
					</span>
				)}
			</div>
			<Link className="settings-reconcile__queue-link" to="/downloads">
				{t('settings.chapterCacheQueueOpen')}
			</Link>
		</div>
	);
}

function ReconcileBody({ data }: { data: ReconcileStatus }) {
	const { t } = useTranslation();
	const trigger = useTriggerChapterCacheReconcile();
	const cancel = useCancelChapterCacheReconcile();
	const running = isReconcileRunning(data);
	const terminal = isReconcileTerminal(data);
	const display = reconcileDisplayStatus(data);
	const meta = STATUS_META[display];
	const [now, setNow] = useState(() => Date.now());

	useEffect(() => {
		if (!running) return;
		setNow(Date.now());
		const timer = window.setInterval(() => setNow(Date.now()), 1000);
		return () => window.clearInterval(timer);
	}, [running, data.startedAt]);

	const ratio = reconcileProgressRatio(data);
	const progressLabel =
		ratio !== null
			? t('settings.chapterCacheReconcileProgress', {
					processed: data.processed,
					total: data.total
				})
			: t('settings.chapterCacheReconcileCounting');

	return (
		<>
			<div className="settings-reconcile__head">
				<span className="settings-reconcile__title">
					{t('settings.chapterCacheReconcileTitle')}
				</span>
				<span
					className="settings-reconcile__status"
					data-testid="cache-reconcile-status"
					aria-live="polite"
				>
					<Chip color={meta.color}>{t(meta.key)}</Chip>
				</span>
			</div>
			{running && (
				<div className="settings-reconcile__progress" data-testid="cache-reconcile-progress">
					<ProgressBar value={ratio} label={progressLabel} />
					<div className="settings-reconcile__meta">
						<span>{progressLabel}</span>
						<span>
							{t('settings.chapterCacheReconcileElapsed', {
								duration: formatDuration(reconcileElapsedMs(data, now))
							})}
						</span>
					</div>
				</div>
			)}
			{terminal && data.finishedAt !== null && (
				<p className="settings-reconcile__meta">
					{t('settings.chapterCacheReconcileLastRun', {
						time: relativeTime(data.finishedAt),
						duration: formatDuration(data.durationMs ?? 0),
						processed: data.processed
					})}
				</p>
			)}
			{data.status === 'failed' && data.error && (
				<p className="settings-backup__warn">
					{t('settings.chapterCacheReconcileError', { error: data.error })}
				</p>
			)}
			<div className="settings-reconcile__actions">
				<Button
					variant="primary"
					data-testid="cache-reconcile-run"
					loading={trigger.isPending || running}
					disabled={trigger.isPending || running}
					onClick={() => trigger.mutate()}
				>
					{t('settings.chapterCacheReconcileRun')}
				</Button>
				{running && (
					<Button
						data-testid="cache-reconcile-cancel"
						loading={cancel.isPending}
						disabled={cancel.isPending || data.cancelRequested}
						onClick={() => cancel.mutate()}
					>
						{t('settings.chapterCacheReconcileCancel')}
					</Button>
				)}
			</div>
		</>
	);
}

export function ChapterCacheReconcile() {
	const { t } = useTranslation();
	const status = useChapterCacheReconcileStatus();
	const data = status.data;
	const reconciling = isReconcileRunning(data);
	return (
		<div className="settings-reconcile" data-testid="cache-reconcile">
			{!data ? (
				status.isError ? (
					<>
						<div className="settings-reconcile__head">
							<span className="settings-reconcile__title">
								{t('settings.chapterCacheReconcileTitle')}
							</span>
						</div>
						<p className="settings-backup__warn">
							{t('settings.chapterCacheReconcileLoadFailed')}
						</p>
						<Button
							disabled={status.isFetching}
							loading={status.isFetching}
							onClick={() => void status.refetch()}
						>
							{t('settings.retry')}
						</Button>
					</>
				) : (
					<>
						<div className="settings-reconcile__head">
							<span className="settings-reconcile__title">
								{t('settings.chapterCacheReconcileTitle')}
							</span>
						</div>
						<Skeleton height={32} />
					</>
				)
			) : (
				<>
					{status.isError && (
						<div className="settings-reconcile__warning">
							<p className="settings-backup__warn">
								{t('settings.chapterCacheReconcileLoadFailed')}
							</p>
							<Button
								disabled={status.isFetching}
								loading={status.isFetching}
								onClick={() => void status.refetch()}
							>
								{t('settings.retry')}
							</Button>
						</div>
					)}
					<ReconcileBody data={data} />
				</>
			)}
			<DownloadQueueSummary reconciling={reconciling} />
		</div>
	);
}
