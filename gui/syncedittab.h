#ifndef FLACCHOP_SYNCEDITTAB_H
#define FLACCHOP_SYNCEDITTAB_H

// Sync Edit tab — synchronized time-range cuts across a file set.
//
// Use case: a tape capture session produces a SET of files (e.g. 2x RF +
// 1-5x audio) that all cover the SAME tape time. Removing dead space
// (blank tape at the start/end) from every file individually is tedious;
// this tab applies ONE time range (IN/OUT, real tape seconds) to every
// file in the set at once — each file gets its own sample counts derived
// from its own probed real rate, so the cuts land at the same tape
// position in every file.
//
// Model:
//  - A queue of files (Add… / Remove / Clear; duplicate-safe; probed
//    on add so the table shows format / rate / duration per file).
//  - ONE time range: IN (start keeping) and OUT (stop keeping; 0/empty =
//    to the end of each file), in real tape seconds (HH:MM:SS or decimal).
//  - A live preview of the per-file cut plan (each file's start/length
//    samples at its own rate) that updates as the time range changes.
//  - Optional output settings (rate / bits / filter, like the Batch tab).
//  - Process: cuts every file at the same tape time range, using each
//    file's own probed rate to convert the time range to sample counts.
//  - Parallel processing + per-job cancel (the Batch tab model).

#include <QHash>
#include <QObject>
#include <QStringList>
#include <QWidget>

#include <atomic>
#include <memory>
#include <vector>

class QLabel;
class QLineEdit;
class QPushButton;
class QComboBox;
class QCheckBox;
class QTableWidget;
class QProgressBar;

// Per-job probe result (stored per queued file for the preview + cut).
struct SyncProbeInfo {
    bool ok = false;
    QString error;
    double realRateHz = 0.0;    // the file's resolved real rate
    bool isRf = false;
    quint64 totalSamples = 0;
    bool totalKnown = false;
    double totalSeconds = 0.0;   // total / realRateHz
    uint format = 0;            // FcProbe format code
    uint bits = 0;
    uint channels = 0;
};

// Per-job status reporter (the Batch tab model).
class SyncJobSignaller : public QObject {
    Q_OBJECT
public:
    explicit SyncJobSignaller(QObject* parent = nullptr) : QObject(parent) {}
signals:
    void statusChanged(int row, const QString& text);
};

// One sync run's whole state (jobs, futures, cancel flags, counters), owned
// on the heap for exactly as long as the run lasts. Defined in the .cpp.
struct SyncRun;

class SyncEditTab : public QWidget {
    Q_OBJECT

public:
    explicit SyncEditTab(QWidget* parent = nullptr);

    // Append capture files to the set (normalized + dedup). Returns how
    // many were newly added. Refused while a run is in flight.
    int addInputFiles(const QStringList& files);

    bool isBusy() const { return m_running; }

    // CLI-->GUI load testing (the Batch tab's automation model, see
    // MainWindow's FLAC_CHOP_GUI_SYNC_* hook): add `files`, wait for their
    // probes, optionally add `moreFiles` (the "add to an already-probed set"
    // case), set the IN/OUT boxes and — with `autorun` — press Process. Every
    // sync run writes a JSON report (rows as displayed + per-job results) to
    // FLAC_CHOP_GUI_TEST_OUT when that is set, and FLAC_CHOP_GUI_TEST_QUIT
    // exits the app after it.
    void automatedAddAndRun(const QStringList& files, const QStringList& moreFiles,
                            const QString& inText, const QString& outText,
                            bool autorun);
    // Set the "Parallel processing" option exactly like a user click.
    void setParallelOption(bool on);
    // Press Stop (automation: FLAC_CHOP_GUI_SYNC_STOP_AFTER_MS).
    void requestStop() { stopProcess(); }

private slots:
    void addFilesDialog();
    void removeSelected();
    void clearQueue();
    void processQueue();
    void stopProcess();
    void browseOutDir();
    void onOutDirEdited();
    void onTimeRangeChanged();
    void onModeChanged();
    void onProbeFinished();

private:
    void buildUi();
    void refreshQueueTable();
    void refreshOutDirPlaceholder();
    void setRowStatus(int row, const QString& text, const QString& color = QString());
    int rowForInput(const QString& input) const;
    void setControlsEnabled(bool enabled);
    QString queuedFileKey(const QString& input) const;
    void startProbe(const QString& input);
    void renderRow(int row);
    void pumpRun();
    void finishRun();
    void writeAutomationReport(const QString& summary);
    void automationStep();
    void refreshPreview();
    static bool parseHms(const QString& s, double& outSec);

    // --- queue state (GUI thread only) ---
    QStringList m_inputs;                 // normalized, unique, in queue order
    QHash<QString, int> m_rowOfInput;    // queuedFileKey -> row
    QHash<QString, SyncProbeInfo> m_probeInfo; // queuedFileKey -> probe result

    // --- probe state ---
    int m_probingCount = 0;              // > 0 while probes are in flight

    // --- run state ---
    bool m_running = false;
    bool m_stopRequested = false;        // GUI thread only
    std::shared_ptr<SyncRun> m_run;      // the run in flight (null when idle)

    // --- automation (FLAC_CHOP_GUI_SYNC_*; inert unless armed) ---
    bool m_autoArmed = false;
    bool m_autoRun = false;
    QStringList m_autoMoreFiles;
    QString m_autoIn;
    QString m_autoOut;

    // --- widgets ---
    QTableWidget* m_queue = nullptr;
    QLabel* m_queueSummaryLabel = nullptr;
    QLineEdit* m_inEdit = nullptr;       // IN time (HH:MM:SS or decimal seconds)
    QLineEdit* m_outEdit = nullptr;     // OUT time (0/empty = to the end)
    QLabel* m_inLabel = nullptr;        // live IN display (seconds)
    QLabel* m_outLabel = nullptr;       // live OUT display (seconds)
    QLabel* m_previewLabel = nullptr;    // per-file cut preview
    QLineEdit* m_outDirEdit = nullptr;
    QPushButton* m_outDirBrowseBtn = nullptr;
    QComboBox* m_modeCombo = nullptr;
    QComboBox* m_bitsCombo = nullptr;
    QCheckBox* m_filterCheck = nullptr;
    QCheckBox* m_parallelCheck = nullptr;
    QCheckBox* m_overwriteCheck = nullptr;
    QCheckBox* m_verifyCheck = nullptr;   // bit-perfect output verification
    QPushButton* m_addBtn = nullptr;
    QPushButton* m_removeBtn = nullptr;
    QPushButton* m_clearBtn = nullptr;
    QPushButton* m_processBtn = nullptr;
    QPushButton* m_stopBtn = nullptr;
    QProgressBar* m_progress = nullptr;
    QLabel* m_statusLabel = nullptr;
};

#endif // FLACCHOP_SYNCEDITTAB_H
