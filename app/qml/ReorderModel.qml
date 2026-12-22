import QtQuick

// Rex sends whole snapshots. Keep the delegates alive across snapshots so
// Row/Column can move the existing items, including on keyboard reorders.
ListModel {
    required property var items
    property var byKey: ({})

    function sync() {
        const next = {};
        const keys = [];
        for (const item of items) {
            const key = item.window_id || JSON.stringify([item.host, item.session_id]);
            keys.push(key);
            next[key] = item;
        }
        for (let i = count - 1; i >= 0; --i) {
            if (!next[get(i).itemKey]) remove(i);
        }
        byKey = next;
        for (let i = 0; i < keys.length; ++i) {
            if (i < count && get(i).itemKey === keys[i]) continue;
            let j = i + 1;
            while (j < count && get(j).itemKey !== keys[i]) ++j;
            if (j < count) move(j, i, 1);
            else insert(i, { itemKey: keys[i] });
        }
    }
    onItemsChanged: sync()
}
