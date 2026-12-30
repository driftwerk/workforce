import { gateway } from "../api-client";

/** A service that makes media, and the person's own accounts at it. */
export interface MediaConnector {
  id: string;
  name: string;
  about: string;
  /** The usual one first; empty where there is one. */
  regions: string[];
  accounts: string[];
}

export interface MediaModel {
  id: string;
  name: string;
  about?: string;
}

/** The models to choose from for one thing an account makes. */
export interface ModelChoice {
  makes: string;
  chosen: string | null;
  models: MediaModel[];
}

export interface ModelChoices {
  choices: ModelChoice[];
  notes: string[];
  readAt: string;
  /** Why this is an earlier list and not one read now. */
  stale: string | null;
}

export interface NewMediaAccount {
  name: string;
  api_key: string;
  region?: string;
}

const at = (connector: string, account: string) =>
  `/api/me/media/${encodeURIComponent(connector)}/${encodeURIComponent(account)}`;

export const myMediaApi = {
  list: () => gateway.get<{ connectors: MediaConnector[] }>("/api/me/media"),
  add: (connector: string, account: NewMediaAccount) =>
    gateway.post<{ name: string; account: string }>(
      `/api/me/media/${encodeURIComponent(connector)}`,
      account,
    ),
  remove: (connector: string, account: string) => gateway.del<void>(at(connector, account)),
  models: (connector: string, account: string, refresh = false) =>
    gateway.get<ModelChoices>(`${at(connector, account)}/models${refresh ? "?refresh=true" : ""}`),
  choose: (connector: string, account: string, makes: string, model: string | null) =>
    gateway.put<ModelChoices>(`${at(connector, account)}/models`, { makes, model }),
};
