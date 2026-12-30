import { Link } from 'react-router-dom';
import { useTranslation } from 'react-i18next';
import { useDownloadQueueSummary } from '../../api/hooks';

export function DownloadQueueSummary() {
	const { t } = useTranslation();
	const { data } = useDownloadQueueSummary();
	if (!data) return null;
	const active = data.running || data.queued > 0 || data.downloading > 0 || data.paused > 0;
	if (!active && data.error === 0) return null;
	return (
		<div className="settings-queue" data-testid="download-queue-summary">
			<div className="settings-queue__body">
				<span className="settings-queue__title">{t('settings.chapterCacheQueueTitle')}</span>
				<span className="settings-queue__meta">
					{t('settings.chapterCacheQueueCounts', {
						queued: data.queued,
						downloading: data.downloading,
						paused: data.paused,
						failed: data.error,
						finished: data.finished
					})}
				</span>
			</div>
			<Link className="settings-queue__link" to="/downloads">
				{t('settings.chapterCacheQueueOpen')}
			</Link>
		</div>
	);
}
