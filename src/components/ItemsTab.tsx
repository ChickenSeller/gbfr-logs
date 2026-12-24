import { Group, Loader, Table, Text } from "@mantine/core";
import { invoke } from "@tauri-apps/api";
import { useEffect, useMemo, useState } from "react";
import toast from "react-hot-toast";
import { useTranslation } from "react-i18next";

import { itemName } from "@/combatLog";
import { CombatLogEntry } from "@/types";

type Props = {
  id: string;
};

type Row = { itemId: number; duringQuest: number; rewards: number };

/** The items the quest gave, from the saved combat log: gained on the way, and its rewards. */
export const ItemsTab = ({ id }: Props) => {
  const { t, i18n } = useTranslation();
  const [entries, setEntries] = useState<CombatLogEntry[] | null>(null);

  useEffect(() => {
    setEntries(null);
    invoke<CombatLogEntry[]>("fetch_combat_log", { id: Number(id) })
      .then(setEntries)
      .catch((error) => {
        toast.error(String(error));
        setEntries([]);
      });
  }, [id]);

  const rows = useMemo(() => {
    const byItem = new Map<number, Row>();
    for (const entry of entries ?? []) {
      if (entry.kind !== "itemGained") continue;
      const row = byItem.get(entry.itemId) ?? { itemId: entry.itemId, duringQuest: 0, rewards: 0 };
      if (entry.reward) row.rewards += entry.count;
      else row.duringQuest += entry.count;
      byItem.set(entry.itemId, row);
    }
    return [...byItem.values()]
      .map((row) => ({ ...row, name: itemName(row.itemId), total: row.duringQuest + row.rewards }))
      .sort((a, b) => b.total - a.total || a.name.localeCompare(b.name));
    // The language is a dependency: names are translated when the rows are built.
  }, [entries, i18n.language]);

  if (entries === null) {
    return (
      <Group mt="md">
        <Loader size="sm" />
        <Text size="sm">{t("ui.combat-log.loading")}</Text>
      </Group>
    );
  }
  if (rows.length === 0) {
    return (
      <Text mt="md" size="sm" c="dimmed">
        {t("ui.items-tab.empty")}
      </Text>
    );
  }
  return (
    <>
      <Text mt="md" size="xs" c="dimmed">
        {t("ui.items-tab.kinds", { count: rows.length })}
      </Text>
      <Table striped highlightOnHover mt="xs">
        <Table.Thead>
          <Table.Tr>
            <Table.Th>{t("ui.items-tab.item")}</Table.Th>
            <Table.Th ta="right">{t("ui.items-tab.during-quest")}</Table.Th>
            <Table.Th ta="right">{t("ui.items-tab.rewards")}</Table.Th>
            <Table.Th ta="right">{t("ui.items-tab.total")}</Table.Th>
          </Table.Tr>
        </Table.Thead>
        <Table.Tbody>
          {rows.map((row) => (
            <Table.Tr key={row.itemId}>
              <Table.Td>{row.name}</Table.Td>
              <Table.Td ta="right">{row.duringQuest || ""}</Table.Td>
              <Table.Td ta="right">{row.rewards || ""}</Table.Td>
              <Table.Td ta="right">{row.total}</Table.Td>
            </Table.Tr>
          ))}
        </Table.Tbody>
      </Table>
    </>
  );
};
