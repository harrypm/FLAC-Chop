#include "syncedittab.h"

#include "stemutil.h"
#include "flacchop.h"

#include <QAbstractItemView>
#include <QCheckBox>
#include <QColor>
#include <QComboBox>
#include <QCoreApplication>
#include <QDateTime>
#include <QDir>
#include <QFile>
#include <QFileDialog>
#include <QFileInfo>
#include <QFormLayout>
#include <QGroupBox>
#include <QHBoxLayout>
#include <QHeaderView>
#include <QJsonArray>
#include <QJsonDocument>
#include <QJsonObject>
#include <QLabel>
#include <QLineEdit>
#include <QMessageBox>
#include <QProgressBar>
#include <QPushButton>
#include <QSet>
#include <QSettings>
#include <QSignalBlocker>
#include <QTableWidget>
#include <QTableWidgetItem>
#include <QThread>
#include <QTimer>
#include <QVBoxLayout>
#include <QtConcurrent>

#include <algorithm>
#include <chrono>
#include <cmath>
#include <future>
#include <utility>
#include <vector>

// Per-job outcome, collected from the futures in queue order.
namespace {
struct SyncResult {
    bool ok = false;
    bool cancelled = false;
    QString message;
    qint64 elapsedMSecs = 0; // wall-clock processing time of the job
    QString verify; // the "verify: …" verdict line from the notes, if any
};

// One file's cut in a sync run.
struct SyncJob {
    QString input;
    QString output;
    quint64 startSamples = 0;
    quint64 lengthSamples = 0;
    bool isRf = false;
    int row = -1;
};

QString normalizeInputPath(const QString& raw)
{
    QString t = raw.trimmed();
    if (t.isEmpty())
        return QString();
    const QString clean = QDir::cleanPath(QDir::fromNativeSeparators(t));
    return QFileInfo(clean).absoluteFilePath();
}

// Canonical output path: <outdir-or-input-dir>/<renamed-stem>-sync.flac
// (the Batch tab naming, with a -sync suffix to distinguish Sync Edit
// outputs from batch outputs on the same files).
QString canonicalSyncOutputPath(const QString& input, const QString& outDir,
                                quint64 modeHz, uint bits)
{
    const QFileInfo info(input);
    QString stem = renamedOutputStem(input, modeHz, bits);
    if (stem.isEmpty())
        stem = info.completeBaseName() + QStringLiteral("-sync");
    else
        stem += QStringLiteral("-sync");
    const QString name = stem + QStringLiteral(".flac");
    const QString dir = outDir.isEmpty() ? info.absolutePath() : outDir;
    return QDir(dir).filePath(name);
}

QString reserveUnique(const QString& path, QSet<QString>& reserved)
{
    if (!reserved.contains(path.toLower())) {
        reserved.insert(path.toLower());
        return path;
    }
    const QFileInfo info(path);
    const QString dir = info.absolutePath();
    const QString stem = info.completeBaseName();
    const QString suffix = info.completeSuffix();
    for (int n = 2;; ++n) {
        const QString cand = QDir(dir).filePath(
            suffix.isEmpty()
                ? QStringLiteral("%1_%2").arg(stem).arg(n)
                : QStringLiteral("%1_%2.%3").arg(stem).arg(n).arg(suffix));
        if (!reserved.contains(cand.toLower())) {
            reserved.insert(cand.toLower());
            return cand;
        }
    }
}

const char* kFmtNames[] = { "FLAC", "WAV", "u8", "s8", "u16", "s16",
                            "Ogg FLAC", "lds" };

QString formatName(uint fmt)
{
    return (fmt < 8) ? QString::fromLatin1(kFmtNames[fmt]) : QStringLiteral("?");
}

QString secsToHms(double s)
{
    if (s < 0.0)
        s = 0.0;
    int whole = int(std::floor(s));
    int h = whole / 3600;
    int m = (whole % 3600) / 60;
    int sec = whole % 60;
    int ms = int(std::round((s - whole) * 1000.0));
    if (ms == 1000) { ms = 0; sec++; if (sec == 60) { sec = 0; m++; if (m == 60) { m = 0; h++; } } }
    return QStringLiteral("%1:%2:%3.%4")
        .arg(h, 2, 10, QLatin1Char('0'))
        .arg(m, 2, 10, QLatin1Char('0'))
        .arg(sec, 2, 10, QLatin1Char('0'))
        .arg(ms, 3, 10, QLatin1Char('0'));
}

// A single probe request + its result, moved across the future.
struct SyncProbeTask {
    QString path;
    FcProbe probe;
};
} // namespace

// One sync run's whole state. It lives on the heap, owned by the tab
// (m_run) for exactly as long as the run lasts, and the worker threads share
// ownership of their own cancel flags.
//
// The first version kept all of this in locals of processQueue() and handed
// references to them to a timer lambda — but processQueue() returns as soon
// as the timer is started. Its std::async futures then blocked in their
// destructors until every job had finished (the window froze for the whole
// run, Stop included), and the timer afterwards ran against a dead stack
// frame.
struct SyncRun {
    std::vector<SyncJob> jobs;
    std::vector<std::future<SyncResult>> futures;           // valid once launched
    std::vector<std::shared_ptr<std::atomic<int>>> cancel;  // one flag per job
    std::vector<char> state;        // 0 = waiting, 1 = running, 2 = finished
    std::vector<SyncResult> results;
    int maxParallel = 1;            // launch window ("Parallel processing")
    int nextToLaunch = 0;
    int running = 0;
    int peakRunning = 0;            // most jobs ever in flight at once
    int finished = 0;
    int done = 0, failed = 0, cancelled = 0;
    int verifiedPassed = 0, verifyFlagged = 0;
    qint64 startMSecs = 0;
    quint64 outRate = 0;
    uint outBits = 0;
    bool filter = false;
    QTimer* timer = nullptr;

    // Torn down mid-run (the window is closing): cancel every job first, so
    // the futures' destructors — which wait for their threads — return in
    // moments instead of after the cuts.
    ~SyncRun()
    {
        for (auto& c : cancel)
            c->store(1);
    }
};

// --- Constructor -----------------------------------------------------------

SyncEditTab::SyncEditTab(QWidget* parent)
    : QWidget(parent)
{
    buildUi();
    refreshOutDirPlaceholder();
    // Restore the persisted verify preference (default on — data-handling
    // safety net for the sync-cut workflow).
    {
        QSettings s;
        m_verifyCheck->setChecked(s.value(QStringLiteral("sync/verify"), true).toBool());
    }
    {
        QByteArray why(600, '\0');
        if (fc_sox_problem(why.data(), why.size()) != 0)
            m_statusLabel->setText(tr("WARNING: %1").arg(QString::fromUtf8(why.constData())));
    }
}

// --- Queue management --------------------------------------------------------

int SyncEditTab::addInputFiles(const QStringList& files)
{
    // Adding is refused only while a run is in flight. It used to be refused
    // while ANY probe was still running too — a second file dropped while
    // the first was being probed was turned away as "already in the set".
    if (m_running)
        return 0;
    QStringList fresh;
    for (const QString& raw : files) {
        const QString in = normalizeInputPath(raw);
        if (in.isEmpty())
            continue;
        if (m_rowOfInput.contains(queuedFileKey(in)))
            continue;
        m_inputs.append(in);
        m_rowOfInput.insert(queuedFileKey(in), m_inputs.size() - 1);
        fresh.append(in);
    }
    if (!fresh.isEmpty()) {
        refreshQueueTable();
        m_statusLabel->setText(tr("Added %1 file(s). Probing…").arg(fresh.size()));
        for (const QString& in : std::as_const(fresh))
            startProbe(in);
    }
    return fresh.size();
}

void SyncEditTab::addFilesDialog()
{
    if (m_running)
        return;
    const QString startDir = m_inputs.isEmpty()
        ? QDir::homePath()
        : QFileInfo(m_inputs.last()).absolutePath();
    const QStringList files = QFileDialog::getOpenFileNames(
        this, tr("Add capture files to the set"), startDir,
        tr("RF captures (*.flac *.ldf *.oga *.ogg *.wav *.w64 *.u8 *.u16 *.s8 *.s16 *.r8 *.r16 *.8u *.8s *.16u *.16s *.raw *.bin *.pcm *.lds)"
           ";;FLAC / Ogg FLAC files (*.flac *.ldf *.oga *.ogg);;All files (*)"));
    if (files.isEmpty())
        return;
    const int added = addInputFiles(files);
    if (added == 0)
        m_statusLabel->setText(tr("No new files added (already in the set)."));
}

void SyncEditTab::removeSelected()
{
    if (m_running || m_inputs.isEmpty())
        return;
    const QList<QTableWidgetItem*> selected = m_queue->selectedItems();
    if (selected.isEmpty()) {
        m_statusLabel->setText(tr("Select one or more files to remove."));
        return;
    }
    QSet<int> rows;
    for (const QTableWidgetItem* item : selected)
        rows.insert(item->row());
    QStringList surviving;
    for (int i = 0; i < m_inputs.size(); ++i)
        if (!rows.contains(i))
            surviving.append(m_inputs.at(i));
    const int removed = m_inputs.size() - surviving.size();
    m_inputs = surviving;
    QSet<QString> keepKeys;
    for (const QString& in : surviving)
        keepKeys.insert(queuedFileKey(in));
    QSet<QString> toRemove;
    for (auto it = m_probeInfo.keyBegin(); it != m_probeInfo.keyEnd(); ++it)
        if (!keepKeys.contains(*it))
            toRemove.insert(*it);
    for (const QString& k : toRemove)
        m_probeInfo.remove(k);
    refreshQueueTable();
    refreshPreview();
    m_statusLabel->setText(tr("Removed %1 file(s) (remaining: %2).")
        .arg(removed).arg(m_inputs.size()));
}

void SyncEditTab::clearQueue()
{
    if (m_running || m_inputs.isEmpty())
        return;
    m_inputs.clear();
    m_probeInfo.clear();
    refreshQueueTable();
    refreshPreview();
    m_statusLabel->setText(tr("Cleared the file set."));
}

// --- Probe (off-thread, the MainWindow model) --------------------------------

void SyncEditTab::startProbe(const QString& input)
{
    const QString key = queuedFileKey(input);
    ++m_probingCount;

    auto* watcher = new QFutureWatcher<SyncProbeTask>(this);
    connect(watcher, &QFutureWatcher<SyncProbeTask>::finished,
            this, [this, watcher, key]() {
        watcher->deleteLater();
        const SyncProbeTask task = watcher->result();
        --m_probingCount;
        // The file may have been removed (or the set cleared) while its probe
        // ran: drop the result. Rows are looked up by key, never by the row
        // index the probe started on — the table may have changed since.
        const int row = m_rowOfInput.value(key, -1);
        if (row >= 0) {
            SyncProbeInfo info;
            if (task.probe.ok) {
                info.ok = true;
                info.realRateHz = task.probe.real_rate_hz;
                info.isRf = task.probe.is_rf != 0;
                info.totalSamples = task.probe.total_samples;
                info.totalKnown = task.probe.total_samples_known != 0;
                info.totalSeconds = info.realRateHz > 0.0
                    ? double(info.totalSamples) / info.realRateHz : 0.0;
                info.format = task.probe.format;
                info.bits = task.probe.bits_per_sample;
                info.channels = task.probe.channels;
            } else {
                info.ok = false;
                info.error = QString::fromUtf8(task.probe.error);
            }
            m_probeInfo.insert(key, info);
            renderRow(row);
        }

        if (m_probingCount == 0) {
            refreshPreview();
            int failed = 0;
            for (const QString& in : std::as_const(m_inputs)) {
                const auto it = m_probeInfo.constFind(queuedFileKey(in));
                if (it != m_probeInfo.constEnd() && !it->ok)
                    ++failed;
            }
            m_statusLabel->setText(failed > 0
                ? tr("%1 of %2 probed OK (%3 failed — see the Status column).")
                    .arg(m_inputs.size() - failed).arg(m_inputs.size()).arg(failed)
                : tr("%1 file(s) probed. Set the time range, then Process.")
                    .arg(m_inputs.size()));
            if (m_autoArmed)
                automationStep();
        }
    });

    watcher->setFuture(QtConcurrent::run([input]() {
        SyncProbeTask task;
        task.path = input;
        fc_probe(input.toUtf8().constData(), &task.probe);
        return task;
    }));
}

void SyncEditTab::onProbeFinished()
{
    // Probes complete inline (lambda in startProbe); this slot is a
    // no-op kept for MOC compatibility with the header declaration.
}

// --- Time range ----------------------------------------------------------------

bool SyncEditTab::parseHms(const QString& s, double& outSec)
{
    QString t = s.trimmed();
    if (t.isEmpty()) {
        outSec = 0.0;
        return true;    // empty = 0
    }
    const QStringList parts = t.split(QLatin1Char(':'));
    if (parts.size() > 3)
        return false;
    bool ok = false;
    double h = 0.0, m = 0.0, sec = 0.0;
    if (parts.size() == 3) {
        h = parts[0].toDouble(&ok);
        if (!ok || h < 0.0) return false;
        m = parts[1].toDouble(&ok);
        if (!ok || m < 0.0 || m >= 60.0) return false;
        sec = parts[2].toDouble(&ok);
        if (!ok || sec < 0.0 || sec >= 60.0) return false;
    } else if (parts.size() == 2) {
        m = parts[0].toDouble(&ok);
        if (!ok || m < 0.0) return false;
        sec = parts[1].toDouble(&ok);
        if (!ok || sec < 0.0 || sec >= 60.0) return false;
    } else {
        sec = parts[0].toDouble(&ok);
        if (!ok || sec < 0.0) return false;
    }
    outSec = h * 3600.0 + m * 60.0 + sec;
    return true;
}

void SyncEditTab::onTimeRangeChanged()
{
    refreshPreview();
}

void SyncEditTab::refreshPreview()
{
    if (!m_previewLabel)
        return;
    double inSec = 0.0, outSec = 0.0;
    const bool inOk = parseHms(m_inEdit->text(), inSec);
    const bool outOk = parseHms(m_outEdit->text(), outSec);
    if (!inOk || !outOk) {
        m_previewLabel->setText(tr("Invalid time — use HH:MM:SS, MM:SS, or SS.mmm"));
        m_processBtn->setEnabled(false);
        return;
    }
    const bool toEnd = (outSec <= 0.0);
    const double cutLen = toEnd ? -1.0 : (outSec - inSec);
    if (!toEnd && cutLen <= 0.0) {
        m_previewLabel->setText(tr("OUT must be after IN (or 0/empty = to the end)."));
        m_processBtn->setEnabled(false);
        return;
    }

    QStringList lines;
    int readyCount = 0;
    for (int row = 0; row < m_inputs.size(); ++row) {
        const QString key = queuedFileKey(m_inputs.at(row));
        const SyncProbeInfo& info = m_probeInfo.value(key);
        if (!info.ok || info.realRateHz <= 0.0)
            continue;
        ++readyCount;
        const quint64 startSamp = quint64(std::round(inSec * info.realRateHz));
        quint64 lenSamp;
        if (toEnd) {
            lenSamp = info.totalSamples > startSamp
                ? info.totalSamples - startSamp : 0;
        } else {
            lenSamp = quint64(std::round(cutLen * info.realRateHz));
            if (info.totalKnown && startSamp + lenSamp > info.totalSamples)
                lenSamp = info.totalSamples - startSamp;
        }
        const QFileInfo fi(m_inputs.at(row));
        lines.append(QStringLiteral("%1: %2 → %3 (%4 samples)")
            .arg(fi.fileName())
            .arg(secsToHms(inSec))
            .arg(secsToHms(toEnd ? info.totalSeconds : outSec))
            .arg(lenSamp));
    }
    if (readyCount == 0) {
        m_previewLabel->setText(tr("Add files to the set to see the cut preview."));
        m_processBtn->setEnabled(false);
        return;
    }
    m_previewLabel->setText(lines.join(QLatin1Char('\n')));
    m_processBtn->setEnabled(m_probingCount == 0 && !m_running);
}

// --- Process --------------------------------------------------------------------

void SyncEditTab::processQueue()
{
    if (m_running || m_inputs.isEmpty())
        return;
    double inSec = 0.0, outSec = 0.0;
    if (!parseHms(m_inEdit->text(), inSec) || !parseHms(m_outEdit->text(), outSec)) {
        QMessageBox::warning(this, tr("Sync Edit"), tr("Invalid IN or OUT time."));
        return;
    }
    const bool toEnd = (outSec <= 0.0);
    const double cutLen = toEnd ? -1.0 : (outSec - inSec);
    if (!toEnd && cutLen <= 0.0) {
        QMessageBox::warning(this, tr("Sync Edit"),
            tr("OUT must be after IN (or 0/empty to cut to the end of each file)."));
        return;
    }

    // Collect the per-file jobs (probe-derived sample counts).
    std::vector<SyncJob> jobs;
    QSet<QString> reserved;
    const quint64 modeHz = m_modeCombo->currentData().toULongLong();
    const uint bits = m_bitsCombo->currentData().toUInt();
    const bool filter = m_filterCheck->isChecked();
    const bool overwrite = m_overwriteCheck->isChecked();
    const QString outDir = m_outDirEdit->text().trimmed();

    for (int row = 0; row < m_inputs.size(); ++row) {
        const QString& input = m_inputs.at(row);
        const QString key = queuedFileKey(input);
        const SyncProbeInfo info = m_probeInfo.value(key);
        if (!info.ok || info.realRateHz <= 0.0)
            continue;

        const quint64 startSamp = quint64(std::round(inSec * info.realRateHz));
        quint64 lenSamp;
        if (toEnd) {
            lenSamp = info.totalSamples > startSamp
                ? info.totalSamples - startSamp : 0;
        } else {
            lenSamp = quint64(std::round(cutLen * info.realRateHz));
            if (info.totalKnown && startSamp + lenSamp > info.totalSamples)
                lenSamp = info.totalSamples > startSamp
                    ? info.totalSamples - startSamp : 0;
        }
        if (lenSamp == 0) {
            setRowStatus(row, tr("Skipped — the time range is outside this file"),
                         QStringLiteral("#b8860b"));
            continue;
        }

        SyncJob job;
        job.input = input;
        job.output = reserveUnique(
            canonicalSyncOutputPath(input, outDir, modeHz, bits), reserved);
        job.startSamples = startSamp;
        job.lengthSamples = lenSamp;
        job.isRf = info.isRf;
        job.row = row;
        jobs.push_back(std::move(job));
    }

    if (jobs.empty()) {
        m_statusLabel->setText(tr("Nothing to process — check the time range."));
        return;
    }

    // Skip-existing / overwrite.
    if (!overwrite) {
        std::vector<SyncJob> run;
        int skipped = 0;
        for (auto& j : jobs) {
            if (QFile::exists(j.output)) {
                setRowStatus(j.row, tr("Skipped — output already exists"),
                            QStringLiteral("#b8860b"));
                ++skipped;
            } else {
                run.push_back(std::move(j));
            }
        }
        if (run.empty()) {
            m_statusLabel->setText(tr("All outputs already exist — nothing to do (tick Overwrite to replace)."));
            return;
        }
        if (skipped > 0)
            m_statusLabel->setText(tr("%1 file(s) skipped (output exists). Processing %2…")
                .arg(skipped).arg(run.size()));
        jobs = std::move(run);
    }

    // Never write onto a queued input.
    for (auto& j : jobs) {
        const QString jKey = queuedFileKey(j.output);
        if (m_rowOfInput.contains(jKey)) {
            const QFileInfo info(j.output);
            for (int n = 2;; ++n) {
                const QString cand = QDir(info.absolutePath()).filePath(
                    QStringLiteral("%1-%2.flac")
                        .arg(info.completeBaseName()).arg(n));
                if (!m_rowOfInput.contains(queuedFileKey(cand))
                    && !QFile::exists(cand)) {
                    j.output = cand;
                    break;
                }
            }
        }
    }

    // Make the output directory if it is not there yet (the Chop tab does).
    if (!outDir.isEmpty() && !QDir().exists(outDir) && !QDir().mkpath(outDir)) {
        m_statusLabel->setText(tr("Cannot create the output directory: %1").arg(outDir));
        return;
    }

    // Apply the bit-perfect verify preference before any job launches (the
    // core reads the global flag per chop).
    fc_set_verify_output(m_verifyCheck->isChecked() ? 1 : 0);

    // --- Run: a heap-owned SyncRun pumped by a timer (see SyncRun) ---
    auto run = std::make_shared<SyncRun>();
    const size_t n = jobs.size();
    run->jobs = std::move(jobs);
    run->futures.resize(n);
    run->state.assign(n, 0);
    run->results.resize(n);
    run->cancel.reserve(n);
    for (size_t i = 0; i < n; ++i)
        run->cancel.push_back(std::make_shared<std::atomic<int>>(0));
    // "Parallel processing" off = one file at a time. (The checkbox was read
    // into a variable nothing used: every job always started at once.)
    run->maxParallel = m_parallelCheck->isChecked()
        ? std::max(1, QThread::idealThreadCount()) : 1;
    run->startMSecs = QDateTime::currentMSecsSinceEpoch();
    run->outRate = modeHz;
    run->outBits = bits;
    run->filter = filter;

    const bool announcedSkips = m_statusLabel->text().contains(QLatin1String("skipped"));
    m_run = run;
    m_running = true;
    m_stopRequested = false;
    setControlsEnabled(false);
    m_stopBtn->setEnabled(true);
    m_stopBtn->setText(tr("Stop"));
    m_progress->setRange(0, int(n));
    m_progress->setValue(0);
    for (const SyncJob& job : run->jobs)
        setRowStatus(job.row, tr("Queued"));
    if (!announcedSkips)
        m_statusLabel->setText(tr("Processing %1 file(s)…").arg(n));

    run->timer = new QTimer(this);
    run->timer->setInterval(30);
    connect(run->timer, &QTimer::timeout, this, &SyncEditTab::pumpRun);
    run->timer->start();
    pumpRun(); // launch the first window now, not one tick later
}

// One tick of the run: collect finished jobs, honour Stop, fill the launch
// window, finish when everything is accounted for. Runs on the GUI thread;
// nothing here blocks.
void SyncEditTab::pumpRun()
{
    const std::shared_ptr<SyncRun> run = m_run; // keep it alive through this tick
    if (!run)
        return;
    const int total = int(run->jobs.size());

    // 1. Collect whatever has finished.
    for (int i = 0; i < total; ++i) {
        if (run->state[size_t(i)] != 1)
            continue;
        auto& fut = run->futures[size_t(i)];
        if (fut.wait_for(std::chrono::seconds(0)) != std::future_status::ready)
            continue;
        SyncResult res;
        try {
            res = fut.get();
        } catch (...) {
            res.ok = false;
            res.message = tr("the job threw an exception");
        }
        run->state[size_t(i)] = 2;
        --run->running;
        ++run->finished;
        const SyncJob& job = run->jobs[size_t(i)];
        if (res.cancelled) {
            setRowStatus(job.row, tr("Cancelled (after %1)")
                             .arg(formatElapsedMSecs(res.elapsedMSecs)),
                         QStringLiteral("#b8860b"));
            ++run->cancelled;
        } else if (res.ok) {
            if (res.verify.startsWith(QLatin1String("verify: PASS")))
                ++run->verifiedPassed;
            else if (!res.verify.isEmpty())
                ++run->verifyFlagged;
            QString text = tr("Done in %1 — %2").arg(
                formatElapsedMSecs(res.elapsedMSecs),
                QDir::toNativeSeparators(job.output));
            if (!res.verify.isEmpty())
                text += QLatin1Char('\n') + res.verify;
            setRowStatus(job.row, text,
                res.verify.startsWith(QLatin1String("verify: FAILED"))
                    ? QStringLiteral("#b8860b")
                    : QStringLiteral("#2d8a4e"));
            ++run->done;
        } else {
            setRowStatus(job.row, tr("Failed (after %1) — %2").arg(
                formatElapsedMSecs(res.elapsedMSecs), res.message.trimmed()),
                QStringLiteral("#c0392b"));
            ++run->failed;
        }
        run->results[size_t(i)] = std::move(res);
        m_progress->setValue(run->finished);
    }

    // 2. Stop: cancel the running jobs, and never start the waiting ones.
    if (m_stopRequested) {
        for (auto& c : run->cancel)
            c->store(1);
        for (int i = 0; i < total; ++i) {
            if (run->state[size_t(i)] != 0)
                continue;
            run->state[size_t(i)] = 2;
            ++run->finished;
            ++run->cancelled;
            run->results[size_t(i)].cancelled = true;
            setRowStatus(run->jobs[size_t(i)].row, tr("Cancelled (not started)"),
                         QStringLiteral("#b8860b"));
        }
        run->nextToLaunch = total;
        m_progress->setValue(run->finished);
    }

    // 3. Fill the launch window.
    while (run->running < run->maxParallel && run->nextToLaunch < total) {
        const int i = run->nextToLaunch++;
        const SyncJob& job = run->jobs[size_t(i)];
        // The worker shares ownership of its flag: the pointer it hands to
        // the core stays valid whatever happens to the tab meanwhile.
        const std::shared_ptr<std::atomic<int>> flag = run->cancel[size_t(i)];
        const QString inPath = job.input;
        const QString outPath = job.output;
        const quint64 startSamp = job.startSamples;
        const quint64 lenSamp = job.lengthSamples;
        const quint64 outRate = run->outRate;
        const uint outBits = run->outBits;
        const qint32 basic = (outRate > 0 && run->filter && job.isRf) ? 1 : 0;
        const qint32 isRf = job.isRf ? 1 : 0;
        setRowStatus(job.row, tr("Working…"));
        run->futures[size_t(i)] = std::async(std::launch::async,
            [inPath, outPath, startSamp, lenSamp, outRate, outBits, basic,
             isRf, flag]() -> SyncResult {
            SyncResult res;
            const qint64 t0 = QDateTime::currentMSecsSinceEpoch();
            if (flag->load() != 0) { // stopped before it started
                res.cancelled = true;
                return res;
            }
            FcChopResult r{};
            fc_chop_ex(inPath.toUtf8().constData(), outPath.toUtf8().constData(),
                        startSamp, lenSamp, outRate, outBits, basic, isRf,
                        &r, reinterpret_cast<const int32_t*>(flag.get()));
            res.ok = r.ok != 0;
            res.message = QString::fromUtf8(r.stderr_buf);
            // Surface the bit-perfect verify verdict (data-handling safety,
            // the same note the Chop tab shows).
            for (const QString& line : res.message.split(QLatin1Char('\n'))) {
                const QString t = line.trimmed();
                if (t.startsWith(QLatin1String("verify:")))
                    res.verify = t;
            }
            res.elapsedMSecs = QDateTime::currentMSecsSinceEpoch() - t0;
            if (!res.ok && flag->load() != 0)
                res.cancelled = true;
            return res;
        });
        run->state[size_t(i)] = 1;
        ++run->running;
        run->peakRunning = std::max(run->peakRunning, run->running);
    }

    // 4. Everything accounted for?
    if (run->finished >= total)
        finishRun();
}

void SyncEditTab::finishRun()
{
    const std::shared_ptr<SyncRun> run = m_run;
    if (!run)
        return;
    if (run->timer) {
        run->timer->stop();
        run->timer->deleteLater();
        run->timer = nullptr;
    }
    const bool stopped = m_stopRequested;
    m_running = false;
    m_stopRequested = false;
    m_stopBtn->setEnabled(false);
    m_stopBtn->setText(tr("Stop"));
    setControlsEnabled(true);
    const QString totalTime = formatElapsedMSecs(
        QDateTime::currentMSecsSinceEpoch() - run->startMSecs);
    QString summary = (stopped ? tr("Sync edit stopped: %1 ok, %2 failed, %3 cancelled. Total time: %4.")
                               : tr("Sync edit done: %1 ok, %2 failed, %3 cancelled. Total time: %4."))
        .arg(run->done).arg(run->failed).arg(run->cancelled).arg(totalTime);
    if (run->verifiedPassed > 0 || run->verifyFlagged > 0)
        summary += tr(" Verified: %1 passed, %2 flagged.")
                       .arg(run->verifiedPassed).arg(run->verifyFlagged);
    m_statusLabel->setText(summary);
    writeAutomationReport(summary);
    m_run.reset(); // every job is finished: nothing left to wait for
    refreshPreview();
}

void SyncEditTab::stopProcess()
{
    if (!m_running)
        return;
    // The next pump tick cancels the running jobs and drops the waiting ones.
    m_stopRequested = true;
    m_stopBtn->setEnabled(false);
    m_stopBtn->setText(tr("Stopping…"));
    m_statusLabel->setText(tr("Stopping — running jobs are cancelled…"));
    if (m_run) {
        for (auto& c : m_run->cancel)
            c->store(1);
    }
}

// --- CLI-->GUI load testing (FLAC_CHOP_GUI_SYNC_*) ---------------------------

void SyncEditTab::automatedAddAndRun(const QStringList& files, const QStringList& moreFiles,
                                     const QString& inText, const QString& outText,
                                     bool autorun)
{
    if (m_running)
        return;
    m_autoArmed = true;
    m_autoRun = autorun;
    m_autoMoreFiles = moreFiles;
    m_autoIn = inText;
    m_autoOut = outText;
    if (addInputFiles(files) == 0 && m_probingCount == 0)
        QTimer::singleShot(0, this, [this]() { automationStep(); });
}

void SyncEditTab::setParallelOption(bool on)
{
    m_parallelCheck->setChecked(on);
}

// Called whenever the set has finished probing during an automated launch.
void SyncEditTab::automationStep()
{
    if (!m_autoArmed || m_probingCount > 0 || m_running)
        return;
    // Stage 2: add to an already-probed set (the case that used to reset
    // every existing row to "probing…" for good).
    if (!m_autoMoreFiles.isEmpty()) {
        const QStringList more = m_autoMoreFiles;
        m_autoMoreFiles.clear();
        if (addInputFiles(more) > 0)
            return; // their probes re-enter here
    }
    m_autoArmed = false;
    m_inEdit->setText(m_autoIn);
    m_outEdit->setText(m_autoOut);
    if (m_autoRun && m_processBtn->isEnabled())
        processQueue();
    // No run started (not asked for, nothing to do, everything skipped):
    // still report the loaded state, or an automated launch would never end.
    if (!m_running)
        writeAutomationReport(m_statusLabel->text());
}

void SyncEditTab::writeAutomationReport(const QString& summary)
{
    const QByteArray reportPath = qgetenv("FLAC_CHOP_GUI_TEST_OUT");
    if (reportPath.isEmpty())
        return;
    // The rows exactly as the table shows them.
    QJsonArray rows;
    for (int r = 0; r < m_queue->rowCount(); ++r) {
        QJsonObject o;
        static const char* kCols[] = { "file", "format", "rate", "duration", "status" };
        for (int c = 0; c < 5; ++c) {
            const QTableWidgetItem* it = m_queue->item(r, c);
            o.insert(QString::fromLatin1(kCols[c]), it ? it->text() : QString());
        }
        rows.append(o);
    }
    QJsonArray jobs;
    if (m_run) {
        for (size_t i = 0; i < m_run->jobs.size(); ++i) {
            const SyncJob& job = m_run->jobs[i];
            const SyncResult& res = m_run->results[i];
            QJsonObject o;
            o.insert(QStringLiteral("input"), job.input);
            o.insert(QStringLiteral("output"), job.output);
            o.insert(QStringLiteral("start_samples"), double(job.startSamples));
            o.insert(QStringLiteral("length_samples"), double(job.lengthSamples));
            o.insert(QStringLiteral("status"),
                     res.cancelled ? QStringLiteral("cancelled")
                                   : (res.ok ? QStringLiteral("ok") : QStringLiteral("failed")));
            o.insert(QStringLiteral("verify"), res.verify);
            o.insert(QStringLiteral("elapsed_ms"), double(res.elapsedMSecs));
            o.insert(QStringLiteral("output_exists"), QFile::exists(job.output));
            if (!res.ok && !res.cancelled)
                o.insert(QStringLiteral("error"), res.message.trimmed());
            jobs.append(o);
        }
    }
    QJsonObject root;
    root.insert(QStringLiteral("rows"), rows);
    root.insert(QStringLiteral("jobs"), jobs);
    root.insert(QStringLiteral("summary"), summary);
    root.insert(QStringLiteral("preview"), m_previewLabel ? m_previewLabel->text() : QString());
    if (m_run) {
        root.insert(QStringLiteral("max_parallel"), m_run->maxParallel);
        root.insert(QStringLiteral("peak_running"), m_run->peakRunning);
    }
    QFile f(QString::fromLocal8Bit(reportPath));
    if (f.open(QIODevice::WriteOnly | QIODevice::Truncate))
        f.write(QJsonDocument(root).toJson(QJsonDocument::Indented));
    if (qEnvironmentVariableIsSet("FLAC_CHOP_GUI_TEST_QUIT"))
        QTimer::singleShot(0, qApp, &QCoreApplication::quit);
}

// --- UI ------------------------------------------------------------------------

void SyncEditTab::buildUi()
{
    auto* lay = new QVBoxLayout(this);
    lay->setContentsMargins(12, 12, 12, 12);
    lay->setSpacing(10);

    // --- File set queue ---
    auto* queueBox = new QGroupBox(tr("File Set (files from the same capture session / tape)"), this);
    auto* queueLay = new QVBoxLayout(queueBox);
    m_queue = new QTableWidget(0, 5, queueBox);
    m_queue->setHorizontalHeaderLabels({tr("File"), tr("Format"), tr("Rate"),
                                        tr("Duration"), tr("Status")});
    m_queue->verticalHeader()->setVisible(false);
    m_queue->setSelectionBehavior(QAbstractItemView::SelectRows);
    m_queue->setSelectionMode(QAbstractItemView::ExtendedSelection);
    m_queue->setEditTriggers(QAbstractItemView::NoEditTriggers);
    m_queue->horizontalHeader()->setSectionResizeMode(0, QHeaderView::Stretch);
    for (int c = 1; c < 5; ++c)
        m_queue->horizontalHeader()->setSectionResizeMode(c, QHeaderView::ResizeToContents);
    m_queue->setToolTip(tr(
        "Files from the same capture session (e.g. 2x RF + 1-5x audio). "
        "All files cover the same tape time. The Sync Edit cut is applied "
        "to every file at the same TAPE position, using each file's own "
        "probed real rate to convert the time range to sample counts."));
    queueLay->addWidget(m_queue);

    auto* queueBtnRow = new QHBoxLayout();
    m_addBtn = new QPushButton(tr("Add…"), queueBox);
    m_removeBtn = new QPushButton(tr("Remove selected"), queueBox);
    m_clearBtn = new QPushButton(tr("Clear"), queueBox);
    m_addBtn->setToolTip(tr("Add capture files to the set (multi-select)."));
    m_removeBtn->setToolTip(tr("Remove the selected rows from the set."));
    m_clearBtn->setToolTip(tr("Clear the whole set."));
    m_queueSummaryLabel = new QLabel(tr("Files in set: 0"), queueBox);
    queueBtnRow->addWidget(m_addBtn);
    queueBtnRow->addWidget(m_removeBtn);
    queueBtnRow->addWidget(m_clearBtn);
    queueBtnRow->addStretch(1);
    queueBtnRow->addWidget(m_queueSummaryLabel);
    queueLay->addLayout(queueBtnRow);
    lay->addWidget(queueBox);

    // --- Sync time range (the ONE edit applied to every file) ---
    auto* rangeBox = new QGroupBox(tr("Sync Time Range (applied to every file at the same tape position)"), this);
    auto* rangeLay = new QFormLayout(rangeBox);
    m_inEdit = new QLineEdit(QStringLiteral("00:00:00"), rangeBox);
    m_inEdit->setToolTip(tr(
        "Where to START keeping content (real tape time). Everything before "
        "this is removed from every file. HH:MM:SS, MM:SS, or SS.mmm."));
    m_outEdit = new QLineEdit(rangeBox);
    m_outEdit->setToolTip(tr(
        "Where to STOP keeping content (real tape time). 0 or empty = keep "
        "to the end of each file. Everything after this is removed."));
    m_previewLabel = new QLabel(rangeBox);
    m_previewLabel->setWordWrap(true);
    rangeLay->addRow(tr("IN (start keeping):"), m_inEdit);
    rangeLay->addRow(tr("OUT (stop keeping):"), m_outEdit);
    rangeLay->addRow(tr("Preview:"), m_previewLabel);
    lay->addWidget(rangeBox);

    // --- Output directory ---
    auto* outDirBox = new QGroupBox(tr("Output Directory"), this);
    auto* outDirLay = new QHBoxLayout(outDirBox);
    m_outDirEdit = new QLineEdit(outDirBox);
    m_outDirEdit->setToolTip(tr("Outputs are written here. Empty = each file's own folder."));
    m_outDirBrowseBtn = new QPushButton(tr("Browse..."), outDirBox);
    outDirLay->addWidget(m_outDirEdit, 1);
    outDirLay->addWidget(m_outDirBrowseBtn, 0);
    lay->addWidget(outDirBox);

    // --- Output processing ---
    auto* setBox = new QGroupBox(tr("Output Processing (applied to every file)"), this);
    auto* setLay = new QFormLayout(setBox);
    m_modeCombo = new QComboBox(setBox);
    m_modeCombo->addItem(tr("Keep source rate"), quint64(0));
    m_modeCombo->addItem(tr("10 MSPS (HiFi FM)"), quint64(10000));
    m_modeCombo->addItem(tr("16 MSPS (VHS experimental)"), quint64(16000));
    m_modeCombo->addItem(tr("20 MSPS"), quint64(20000));
    m_modeCombo->addItem(tr("24 MSPS"), quint64(24000));
    m_modeCombo->addItem(tr("28.6 MSPS (8fsc)"), quint64(28600));
    m_bitsCombo = new QComboBox(setBox);
    m_bitsCombo->addItem(tr("Keep source bit-depth"), uint(0));
    m_bitsCombo->addItem(tr("8-bit"), uint(8));
    m_bitsCombo->addItem(tr("12-bit (MISRC true 12-bit FLAC)"), uint(12));
    m_bitsCombo->addItem(tr("6-bit crush (stored as 8-bit FLAC)"), uint(6));
    m_filterCheck = new QCheckBox(tr("Apply basic RF filter profile"), setBox);
    m_filterCheck->setChecked(true);
    m_filterCheck->setToolTip(tr("The sinc low-pass profile for the selected output rate. Only used when an output rate mode is selected."));
    setLay->addRow(tr("Output mode:"), m_modeCombo);
    setLay->addRow(tr("Bit-depth:"), m_bitsCombo);
    setLay->addRow(QString(), m_filterCheck);
    lay->addWidget(setBox);

    // --- Run options ---
    auto* optBox = new QGroupBox(tr("Sync Edit Options"), this);
    auto* optLay = new QFormLayout(optBox);
    m_parallelCheck = new QCheckBox(tr("Parallel processing"), optBox);
    m_parallelCheck->setChecked(true);
    m_parallelCheck->setToolTip(tr("Run file cuts concurrently, up to %1 jobs at once. Every job runs on a worker thread either way, so Stop always works.")
        .arg(std::max(1, QThread::idealThreadCount())));
    m_overwriteCheck = new QCheckBox(tr("Overwrite existing outputs"), optBox);
    m_overwriteCheck->setToolTip(tr("Unchecked: a file whose output already exists is skipped. Checked: the existing output is replaced."));
    m_verifyCheck = new QCheckBox(tr("Verify output (bit-perfect, before deleting sources)"), optBox);
    m_verifyCheck->setChecked(true);
    m_verifyCheck->setToolTip(tr("After each PLAIN cut, decode the output and compare every sample against the source. PASS proves the cut matches the source exactly; only a cut that covers the whole source is called safe to delete. Processed conversions (rate/bit-depth changed) report a skip instead — keep the source."));
    optLay->addRow(QString(), m_parallelCheck);
    optLay->addRow(QString(), m_overwriteCheck);
    optLay->addRow(QString(), m_verifyCheck);
    lay->addWidget(optBox);

    // --- Process + progress + status ---
    m_processBtn = new QPushButton(tr("Process Sync Edit"), this);
    m_processBtn->setEnabled(false);
    m_stopBtn = new QPushButton(tr("Stop"), this);
    m_stopBtn->setEnabled(false);
    m_stopBtn->setToolTip(tr("Stop the running sync edit: running jobs are cancelled, not-yet-started are skipped."));
    auto* actionLay = new QHBoxLayout();
    actionLay->addWidget(m_processBtn, 1);
    actionLay->addWidget(m_stopBtn, 0);
    m_progress = new QProgressBar(this);
    m_progress->setRange(0, 1);
    m_progress->setValue(0);
    m_progress->setTextVisible(false);
    m_statusLabel = new QLabel(tr("Add a file set from the same capture session (RF + audio files), then set the time range."), this);
    m_statusLabel->setWordWrap(true);
    lay->addLayout(actionLay);
    lay->addWidget(m_progress);
    lay->addWidget(m_statusLabel);
    lay->addStretch(1);

    // --- Connect ---
    connect(m_addBtn, &QPushButton::clicked, this, &SyncEditTab::addFilesDialog);
    connect(m_removeBtn, &QPushButton::clicked, this, &SyncEditTab::removeSelected);
    connect(m_clearBtn, &QPushButton::clicked, this, &SyncEditTab::clearQueue);
    connect(m_processBtn, &QPushButton::clicked, this, &SyncEditTab::processQueue);
    connect(m_stopBtn, &QPushButton::clicked, this, &SyncEditTab::stopProcess);
    connect(m_outDirBrowseBtn, &QPushButton::clicked, this, &SyncEditTab::browseOutDir);
    connect(m_outDirEdit, &QLineEdit::editingFinished, this, &SyncEditTab::onOutDirEdited);
    connect(m_inEdit, &QLineEdit::textChanged, this, &SyncEditTab::onTimeRangeChanged);
    connect(m_outEdit, &QLineEdit::textChanged, this, &SyncEditTab::onTimeRangeChanged);
    connect(m_modeCombo, qOverload<int>(&QComboBox::currentIndexChanged),
            this, &SyncEditTab::onModeChanged);
}

void SyncEditTab::refreshQueueTable()
{
    m_rowOfInput.clear();
    m_queue->clearContents();
    m_queue->setRowCount(m_inputs.size());
    for (int row = 0; row < m_inputs.size(); ++row) {
        const QString& in = m_inputs.at(row);
        auto* pathItem = new QTableWidgetItem(QDir::toNativeSeparators(in));
        pathItem->setToolTip(in);
        m_queue->setItem(row, 0, pathItem);
        for (int c = 1; c < 5; ++c)
            m_queue->setItem(row, c, new QTableWidgetItem());
        m_rowOfInput.insert(queuedFileKey(in), row);
        renderRow(row);
    }
    m_queueSummaryLabel->setText(m_inputs.isEmpty()
        ? tr("Files in set: none")
        : tr("Files in set: %1").arg(m_inputs.size()));
    m_processBtn->setEnabled(!m_inputs.isEmpty() && m_probingCount == 0 && !m_running);
}

// Fill a row's Format / Rate / Duration / Status cells from what is known
// about the file NOW: its probe result when it has one, "probing…" only
// while its probe is really still running. The table is rebuilt on every
// add and remove, and it used to write "probing…" into every row each time
// — so adding a second file, or removing one, left all the already-probed
// rows on "Probing…" for good (nothing was ever going to update them).
void SyncEditTab::renderRow(int row)
{
    if (row < 0 || row >= m_queue->rowCount() || row >= m_inputs.size())
        return;
    const auto it = m_probeInfo.constFind(queuedFileKey(m_inputs.at(row)));
    if (it == m_probeInfo.constEnd()) {
        m_queue->item(row, 1)->setText(tr("probing…"));
        m_queue->item(row, 2)->setText(tr("—"));
        m_queue->item(row, 3)->setText(tr("—"));
        setRowStatus(row, tr("Probing…"));
        return;
    }
    const SyncProbeInfo& info = *it;
    if (info.ok) {
        m_queue->item(row, 1)->setText(formatName(info.format));
        m_queue->item(row, 2)->setText(
            info.isRf
                ? QStringLiteral("%1 MSPS").arg(info.realRateHz / 1e6, 0, 'f', 1)
                : QStringLiteral("%1 Hz").arg(info.realRateHz, 0, 'f', 0));
        m_queue->item(row, 3)->setText(info.totalKnown
            ? secsToHms(info.totalSeconds) : tr("unknown"));
        setRowStatus(row, tr("Ready"), QStringLiteral("#2d8a4e"));
    } else {
        m_queue->item(row, 1)->setText(tr("error"));
        m_queue->item(row, 2)->setText(tr("—"));
        m_queue->item(row, 3)->setText(tr("—"));
        // Say WHY: the reason used to be stored and never shown.
        setRowStatus(row, info.error.trimmed().isEmpty()
                         ? tr("Probe failed")
                         : tr("Probe failed — %1").arg(info.error.trimmed()),
                     QStringLiteral("#c0392b"));
    }
}

void SyncEditTab::setRowStatus(int row, const QString& text, const QString& color)
{
    if (row < 0 || row >= m_queue->rowCount())
        return;
    QTableWidgetItem* item = m_queue->item(row, 4);
    if (!item)
        return;
    item->setText(text);
    item->setToolTip(text);
    if (!color.isEmpty())
        item->setForeground(QColor(color));
    else
        item->setForeground(palette().text());
}

int SyncEditTab::rowForInput(const QString& input) const
{
    return m_rowOfInput.value(queuedFileKey(input), -1);
}

QString SyncEditTab::queuedFileKey(const QString& input) const
{
    return QDir::cleanPath(QDir::fromNativeSeparators(input)).toLower();
}

void SyncEditTab::setControlsEnabled(bool enabled)
{
    m_addBtn->setEnabled(enabled);
    m_removeBtn->setEnabled(enabled);
    m_clearBtn->setEnabled(enabled);
    m_processBtn->setEnabled(enabled && !m_inputs.isEmpty());
    m_outDirEdit->setEnabled(enabled);
    m_outDirBrowseBtn->setEnabled(enabled);
    m_modeCombo->setEnabled(enabled);
    m_bitsCombo->setEnabled(enabled);
    m_filterCheck->setEnabled(enabled);
    m_inEdit->setEnabled(enabled);
    m_outEdit->setEnabled(enabled);
    m_verifyCheck->setEnabled(enabled);
    m_parallelCheck->setEnabled(enabled);
    m_overwriteCheck->setEnabled(enabled);
}

void SyncEditTab::browseOutDir()
{
    const QString cur = m_outDirEdit->text().trimmed();
    const QString startDir = cur.isEmpty() ? QDir::homePath() : cur;
    const QString d = QFileDialog::getExistingDirectory(
        this, tr("Select output directory"), startDir);
    if (d.isEmpty())
        return;
    m_outDirEdit->setText(d);
    refreshOutDirPlaceholder();
}

void SyncEditTab::onOutDirEdited()
{
    refreshOutDirPlaceholder();
}

void SyncEditTab::refreshOutDirPlaceholder()
{
    if (!m_outDirEdit)
        return;
    if (!m_outDirEdit->text().trimmed().isEmpty())
        return;
    m_outDirEdit->setPlaceholderText(tr("(follows input: each file's own folder)"));
}

void SyncEditTab::onModeChanged()
{
    const quint64 outRate = m_modeCombo->currentData().toULongLong();
    m_filterCheck->setEnabled(outRate > 0);
}
