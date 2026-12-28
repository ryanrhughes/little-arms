#include "terminal_item.h"

#include <QElapsedTimer>
#include <QGuiApplication>
#include <QQuickWindow>
#include <algorithm>
#include <array>
#include <cassert>
#include <cstdio>

// The software backend runs the scene graph on the GUI thread. Measure
// synchronization separately from the cost of drawing and grabbing pixels.
class TimedTerminal : public TerminalItem
{
public:
    using TerminalItem::TerminalItem;
    qint64 elapsed = 0;

    QSGNode *updatePaintNode(QSGNode *old, UpdatePaintNodeData *data) override
    {
        QElapsedTimer timer;
        timer.start();
        auto *node = TerminalItem::updatePaintNode(old, data);
        elapsed = timer.nsecsElapsed();
        return node;
    }
};

int main(int argc, char **argv)
{
    QGuiApplication app(argc, argv);
    QQuickWindow window;
    TimedTerminal item(window.contentItem());
    constexpr int cols = 160, rows = 48, warmup = rows + 5;
    item.setBlockId("render-bench");
    item.setSize({item.cellWidth() * cols, item.cellHeight() * rows});
    window.resize(item.size().toSize());
    auto core = TerminalCore::find(item.blockId());
    assert(ghostty_terminal_new(nullptr, &core->terminal, cols, rows) == GHOSTTY_SUCCESS);
    window.show();
    app.processEvents();

    const auto measure = [&](const char *name, auto prepare) {
        std::array<qint64, 101> sync, frame;
        // Fill the viewport and warm the font caches before sampling.
        for (int i = -warmup; i < int(sync.size()); ++i) {
            prepare(i);
            item.elapsed = 0;
            QElapsedTimer timer;
            timer.start();
            item.onOutput();
            const auto image = window.grabWindow();
            const auto elapsed = timer.nsecsElapsed();
            assert(!image.isNull());
            assert(item.elapsed > 0);
            if (i >= 0) {
                sync[i] = item.elapsed;
                frame[i] = elapsed;
            }
        }
        std::sort(sync.begin(), sync.end());
        std::sort(frame.begin(), frame.end());
        std::printf("%-18s sync %7.1f us  frame %7.1f us  frame p95 %7.1f us\n",
                    name, sync[50] / 1e3, frame[50] / 1e3, frame[95] / 1e3);
    };
    const auto write = [&](const char *name, const QByteArray &line, int repeat = 1) {
        measure(name, [&](int i) {
            const auto out = (line + QByteArray::number(i)).repeated(repeat);
            ghostty_terminal_vt_write(core->terminal, reinterpret_cast<const uint8_t *>(out.constData()), out.size());
        });
    };
    const auto plain = "\r\n" + QByteArray("0123456789 abcdef ").repeated(8);
    write("scroll plain", plain);
    write("scroll ANSI", "\r\n\x1b[32mINFO\x1b[0m \x1b[1;34mworker\x1b[0m: compiled "
                         "\x1b[33msrc/main.rs\x1b[0m in \x1b[36m42ms\x1b[0m, build ");
    write("update one row", "\r\x1b[Kcompiling package ");
    write("replace viewport", plain, rows);

    // Extend a selection from the top left across the final row.
    GhosttyPoint p{};
    p.tag = GHOSTTY_POINT_TAG_VIEWPORT;
    GhosttySelection selection{};
    assert(ghostty_terminal_grid_ref(core->terminal, p, &selection.start) == GHOSTTY_SUCCESS);
    measure("drag selection", [&](int i) {
        p.value.coordinate = {uint16_t((i + warmup) % cols), rows - 1};
        assert(ghostty_terminal_grid_ref(core->terminal, p, &selection.end) == GHOSTTY_SUCCESS);
        assert(ghostty_terminal_set(core->terminal, GHOSTTY_TERMINAL_OPT_SELECTION, &selection) == GHOSTTY_SUCCESS);
    });
}
