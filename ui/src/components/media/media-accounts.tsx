import { useState } from "react";
import { Clapperboard, Loader2, Plus, RefreshCw, Trash2 } from "lucide-react";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { SecretInput } from "@/components/subscriptions/secret-input";
import {
  useAddMediaAccount,
  useChooseMediaModel,
  useMediaModels,
  useMyMedia,
  useRefreshMediaModels,
  useRemoveMediaAccount,
} from "@/hooks/use-my-media";
import type { MediaConnector, ModelChoice, ModelChoices } from "@/lib/api/my-media";
import { apiErrorMessage } from "@/lib/api-error";
import { formatRelativeTime } from "@/lib/utils";

const SELECT =
  "h-9 w-full rounded-md border bg-background px-2 text-sm disabled:opacity-50";

const MAKES: Record<string, string> = {
  speech: "Speech",
  sound_effects: "Sound effects",
  music: "Music",
  images: "Images",
  video: "Video",
};

/** `us` is US, `china` is China. */
const regionLabel = (region: string) =>
  region.length <= 2 ? region.toUpperCase() : region.charAt(0).toUpperCase() + region.slice(1);

const makesLabel = (makes: string) => MAKES[makes] ?? makes.replaceAll("_", " ");

/** The default model for one thing an account makes. */
export function ModelSelect({
  choice,
  disabled,
  onChoose,
}: {
  choice: ModelChoice;
  disabled: boolean;
  onChoose: (model: string | null) => void;
}) {
  const { chosen, models } = choice;
  const gone = chosen !== null && !models.some((m) => m.id === chosen);
  return (
    <label className="block space-y-1">
      <span className="text-sm font-medium">{makesLabel(choice.makes)}</span>
      <select
        className={SELECT}
        value={chosen ?? ""}
        disabled={disabled}
        onChange={(e) => onChoose(e.target.value || null)}
      >
        <option value="">No default: the agent chooses</option>
        {gone && <option value={chosen}>{chosen} (not listed now)</option>}
        {models.map((m) => (
          <option key={m.id} value={m.id}>
            {m.name === m.id ? m.id : `${m.name} (${m.id})`}
          </option>
        ))}
      </select>
    </label>
  );
}

/** What to know about a list: when it was read, and what it leaves out. */
export function ListNotes({ listed }: { listed: ModelChoices }) {
  return (
    <div className="space-y-1 text-xs text-muted-foreground">
      <p>Models read from the provider {formatRelativeTime(listed.readAt)}</p>
      {listed.stale && <p className="text-destructive">Showing an earlier list: {listed.stale}</p>}
      {listed.notes.map((note) => (
        <p key={note}>{note}</p>
      ))}
    </div>
  );
}

function AccountRow({ connector, account }: { connector: MediaConnector; account: string }) {
  const listed = useMediaModels(connector.id, account);
  const refresh = useRefreshMediaModels(connector.id, account);
  const choose = useChooseMediaModel(connector.id, account);
  const remove = useRemoveMediaAccount(connector.id);
  const error = remove.error ?? choose.error ?? refresh.error ?? listed.error;

  function handleRemove() {
    if (!confirm(`Remove the ${connector.name} account "${account}"?`)) return;
    remove.mutate(account);
  }

  return (
    <div className="space-y-3 rounded-md border p-3">
      <div className="flex items-center justify-between gap-2">
        <span className="min-w-0 truncate text-sm font-medium">{account}</span>
        <div className="flex shrink-0 gap-2">
          <Button
            size="sm"
            variant="outline"
            onClick={() => refresh.mutate()}
            disabled={refresh.isPending}
          >
            <RefreshCw className={`mr-1 h-4 w-4 ${refresh.isPending ? "animate-spin" : ""}`} />
            Refresh models
          </Button>
          <Button size="sm" variant="outline" onClick={handleRemove} disabled={remove.isPending}>
            <Trash2 className="mr-1 h-4 w-4" />
            Remove
          </Button>
        </div>
      </div>
      {listed.isLoading && <Skeleton className="h-9 w-full" />}
      {listed.data && (
        <>
          <div className="grid gap-3 sm:grid-cols-3">
            {listed.data.choices.map((choice) => (
              <ModelSelect
                key={choice.makes}
                choice={choice}
                disabled={choose.isPending}
                onChoose={(model) => choose.mutate({ makes: choice.makes, model })}
              />
            ))}
          </div>
          <ListNotes listed={listed.data} />
        </>
      )}
      {error && <p className="text-sm text-destructive">{apiErrorMessage(error)}</p>}
    </div>
  );
}

function AddAccount({ connector, onDone }: { connector: MediaConnector; onDone: () => void }) {
  const [form, setForm] = useState({ name: "", api_key: "", region: "" });
  const add = useAddMediaAccount(connector.id);

  function handleAdd() {
    add.mutate(
      { name: form.name.trim(), api_key: form.api_key, region: form.region || undefined },
      { onSuccess: onDone },
    );
  }

  return (
    <div className="space-y-3 rounded-md border p-3">
      <div className="grid gap-3 sm:grid-cols-2">
        <label className="block space-y-1">
          <span className="text-sm font-medium">Account name</span>
          <Input
            value={form.name}
            onChange={(e) => setForm((f) => ({ ...f, name: e.target.value }))}
            placeholder="e.g. studio"
          />
        </label>
        <div className="space-y-1">
          <span className="text-sm font-medium">API key</span>
          <SecretInput
            value={form.api_key}
            onChange={(v) => setForm((f) => ({ ...f, api_key: v }))}
            placeholder={`${connector.name} API key`}
            aria-label={`${connector.name} API key`}
          />
        </div>
        {connector.regions.length > 0 && (
          <label className="block space-y-1">
            <span className="text-sm font-medium">Region</span>
            <select
              className={SELECT}
              value={form.region}
              onChange={(e) => setForm((f) => ({ ...f, region: e.target.value }))}
            >
              {connector.regions.map((region, i) => (
                <option key={region} value={i === 0 ? "" : region}>
                  {i === 0 ? `${regionLabel(region)} (usual)` : regionLabel(region)}
                </option>
              ))}
            </select>
          </label>
        )}
      </div>
      <div className="flex gap-2">
        <Button
          size="sm"
          onClick={handleAdd}
          disabled={!form.name.trim() || !form.api_key || add.isPending}
        >
          {add.isPending && <Loader2 className="mr-1 h-4 w-4 animate-spin" />}
          Check and add
        </Button>
        <Button size="sm" variant="outline" onClick={onDone} disabled={add.isPending}>
          Cancel
        </Button>
      </div>
      {add.error && <p className="text-sm text-destructive">{apiErrorMessage(add.error)}</p>}
    </div>
  );
}

function ConnectorCard({ connector }: { connector: MediaConnector }) {
  const [adding, setAdding] = useState(false);
  const count = connector.accounts.length;
  return (
    <Card>
      <CardHeader>
        <div className="flex items-center justify-between gap-3">
          <div className="flex items-center gap-3">
            <div className="rounded-lg bg-muted p-2">
              <Clapperboard className="h-5 w-5 text-muted-foreground" />
            </div>
            <div>
              <CardTitle className="text-base">{connector.name} (creative tools)</CardTitle>
              <CardDescription>
                {connector.about}. What your agents make is charged to the account they use.
              </CardDescription>
            </div>
          </div>
          <Badge variant={count ? "secondary" : "outline"} className="shrink-0">
            {count === 0 ? "Not configured" : count === 1 ? "1 account" : `${count} accounts`}
          </Badge>
        </div>
      </CardHeader>
      <CardContent className="space-y-3">
        {connector.accounts.map((account) => (
          <AccountRow key={account} connector={connector} account={account} />
        ))}
        {adding ? (
          <AddAccount connector={connector} onDone={() => setAdding(false)} />
        ) : (
          <Button size="sm" variant="outline" onClick={() => setAdding(true)}>
            <Plus className="mr-1 h-4 w-4" />
            Add account
          </Button>
        )}
      </CardContent>
    </Card>
  );
}

/** A card for each service that makes media, with the person's accounts. */
export function MediaAccountCards() {
  const { data, error } = useMyMedia();
  if (error) return <p className="text-sm text-destructive">{apiErrorMessage(error)}</p>;
  return data?.connectors.map((c) => <ConnectorCard key={c.id} connector={c} />);
}
