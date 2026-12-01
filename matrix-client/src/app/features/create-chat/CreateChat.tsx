import {
  Avatar,
  Box,
  Button,
  color,
  config,
  Icon,
  Icons,
  Input,
  MenuItem,
  Spinner,
  Switch,
  Text,
} from 'folds';
import React, { FormEventHandler, useCallback, useEffect, useState } from 'react';
import { ICreateRoomStateEvent, MatrixError, Preset, Visibility } from 'matrix-js-sdk';
import { useNavigate } from 'react-router-dom';
import { SettingTile } from '../../components/setting-tile';
import { SequenceCard } from '../../components/sequence-card';
import { UserAvatar } from '../../components/user-avatar';
import { addRoomIdToMDirect, isUserId } from '../../utils/matrix';
import { useMatrixClient } from '../../hooks/useMatrixClient';
import { AsyncStatus, useAsyncCallback } from '../../hooks/useAsyncCallback';
import { ErrorCode } from '../../cs-errorcode';
import { millisecondsToMinutes, nameInitials } from '../../utils/common';
import { createRoomEncryptionState } from '../../components/create-room';
import { useAlive } from '../../hooks/useAlive';
import { getDirectRoomPath } from '../../pages/pathUtils';
import {
  MEMBER_SEARCH_MIN,
  openSiteDirectMessage,
  searchSiteMembers,
  SiteMember,
} from './siteMembers';

// mitch.pro: people search by site handle or name (GET /api/members), opening
// the DM through POST /api/matrix/dm. A full Matrix ID (@user:server) still
// uses Cinny's own room creation. See docs/matrix-client.md.

const SEARCH_DELAY_MS = 250;

type SearchState =
  | { status: 'idle' }
  | { status: 'loading' }
  | { status: 'done'; members: SiteMember[] }
  | { status: 'error'; message: string };

function MemberRow({
  member,
  opening,
  disabled,
  onOpen,
}: {
  member: SiteMember;
  opening: boolean;
  disabled: boolean;
  onOpen: (member: SiteMember) => void;
}) {
  const name = member.displayName || member.handle;
  return (
    <MenuItem
      type="button"
      size="400"
      radii="400"
      variant="Surface"
      onClick={() => onOpen(member)}
      disabled={disabled}
      before={
        <Avatar size="300" radii="Pill">
          <UserAvatar
            userId={member.handle}
            src={member.pfp || undefined}
            alt={name}
            renderFallback={() => <Text size="H6">{nameInitials(name)}</Text>}
          />
        </Avatar>
      }
      after={
        opening ? (
          <Spinner variant="Secondary" size="200" />
        ) : (
          <Icon size="100" src={Icons.ArrowRight} />
        )
      }
    >
      <Box grow="Yes" direction="Column" style={{ minWidth: 0 }}>
        <Text size="T300" truncate>
          <b>{name}</b>
        </Text>
        <Text size="T200" priority="300" truncate>
          @{member.handle}
        </Text>
      </Box>
    </MenuItem>
  );
}

type CreateChatProps = {
  defaultUserId?: string;
};
export function CreateChat({ defaultUserId }: CreateChatProps) {
  const mx = useMatrixClient();
  const alive = useAlive();
  const navigate = useNavigate();

  const [query, setQuery] = useState(defaultUserId ?? '');
  const [encryption, setEncryption] = useState(true);
  const [search, setSearch] = useState<SearchState>({ status: 'idle' });
  const [opening, setOpening] = useState<string>();
  const [openError, setOpenError] = useState<string>();

  const trimmed = query.trim();
  const matrixId = isUserId(trimmed) ? trimmed : undefined;
  // "@bob" is a site handle, not a Matrix ID; search for "bob".
  const term = matrixId ? '' : trimmed.replace(/^@/, '');
  const suggesting = term.length < MEMBER_SEARCH_MIN;

  useEffect(() => {
    if (matrixId) return undefined;
    const controller = new AbortController();
    const timer = setTimeout(
      () => {
        setSearch({ status: 'loading' });
        searchSiteMembers(suggesting ? '' : term, controller.signal)
          .then((members) => setSearch({ status: 'done', members }))
          .catch((err: Error) => {
            if (!controller.signal.aborted) setSearch({ status: 'error', message: err.message });
          });
      },
      suggesting ? 0 : SEARCH_DELAY_MS
    );
    return () => {
      clearTimeout(timer);
      controller.abort();
    };
  }, [matrixId, term, suggesting]);

  const openMember = useCallback(
    (member: SiteMember) => {
      setOpenError(undefined);
      setOpening(member.handle);
      openSiteDirectMessage(mx, member.handle)
        .then((roomId) => {
          if (alive()) navigate(getDirectRoomPath(roomId));
        })
        .catch((err: Error) => {
          if (alive()) setOpenError(err.message);
        })
        .finally(() => {
          if (alive()) setOpening(undefined);
        });
    },
    [mx, alive, navigate]
  );

  const [createState, create] = useAsyncCallback<string, Error | MatrixError, [string, boolean]>(
    useCallback(
      async (userId, encrypted) => {
        const initialState: ICreateRoomStateEvent[] = [];

        if (encrypted) initialState.push(createRoomEncryptionState());

        const result = await mx.createRoom({
          is_direct: true,
          invite: [userId],
          visibility: Visibility.Private,
          preset: Preset.TrustedPrivateChat,
          initial_state: initialState,
        });

        addRoomIdToMDirect(mx, result.room_id, userId);

        return result.room_id;
      },
      [mx]
    )
  );
  const creating = createState.status === AsyncStatus.Loading;
  const createError = createState.status === AsyncStatus.Error ? createState.error : undefined;
  const busy = creating || opening !== undefined;

  const handleSubmit: FormEventHandler<HTMLFormElement> = (evt) => {
    evt.preventDefault();
    if (busy) return;
    if (matrixId) {
      create(matrixId, encryption).then((roomId) => {
        if (alive()) navigate(getDirectRoomPath(roomId));
      });
      return;
    }
    // Enter opens the first match.
    if (!suggesting && search.status === 'done' && search.members[0]) {
      openMember(search.members[0]);
    }
  };

  const members = search.status === 'done' ? search.members : [];

  return (
    <Box as="form" onSubmit={handleSubmit} grow="Yes" direction="Column" gap="500">
      <Box direction="Column" gap="100">
        <Text size="L400">To</Text>
        <Input
          value={query}
          onChange={(evt: React.ChangeEvent<HTMLInputElement>) => setQuery(evt.target.value)}
          placeholder="Name or @handle"
          name="userIdInput"
          variant="SurfaceVariant"
          size="500"
          radii="400"
          autoFocus
          autoComplete="off"
          disabled={busy}
          before={<Icon size="200" src={Icons.Search} />}
          after={
            search.status === 'loading' && !matrixId ? (
              <Spinner variant="Secondary" size="200" />
            ) : undefined
          }
        />
      </Box>

      {!matrixId && (
        <Box direction="Column" gap="100">
          {suggesting && members.length > 0 && <Text size="L400">Friends</Text>}
          {members.map((member) => (
            <MemberRow
              key={member.handle}
              member={member}
              opening={opening === member.handle}
              disabled={busy}
              onOpen={openMember}
            />
          ))}
          {!suggesting && search.status === 'done' && members.length === 0 && (
            <Text size="T300" priority="300">
              No one found for “{term}”.
            </Text>
          )}
          {search.status === 'error' && (
            <Text size="T300" style={{ color: color.Critical.Main }}>
              {search.message}
            </Text>
          )}
        </Box>
      )}

      {matrixId && (
        <>
          <Box shrink="No" direction="Column" gap="100">
            <Text size="L400">Options</Text>
            <SequenceCard
              style={{ padding: config.space.S300 }}
              variant="SurfaceVariant"
              direction="Column"
              gap="500"
            >
              <SettingTile
                title="End-to-End Encryption"
                description="Only people in the conversation can read messages. Your backup passphrase or another signed-in device restores them on a new device."
                after={
                  <Switch
                    variant="Primary"
                    value={encryption}
                    onChange={setEncryption}
                    disabled={busy}
                  />
                }
              />
            </SequenceCard>
          </Box>
          <Box shrink="No" direction="Column" gap="200">
            <Button
              type="submit"
              size="500"
              variant="Primary"
              radii="400"
              disabled={busy}
              before={creating && <Spinner variant="Primary" fill="Solid" size="200" />}
            >
              <Text size="B500" truncate>
                Message {matrixId}
              </Text>
            </Button>
          </Box>
        </>
      )}

      {(openError || createError) && (
        <Box style={{ color: color.Critical.Main }} alignItems="Center" gap="200">
          <Icon src={Icons.Warning} filled size="100" />
          <Text size="T300" style={{ color: color.Critical.Main }}>
            <b>
              {createError instanceof MatrixError && createError.name === ErrorCode.M_LIMIT_EXCEEDED
                ? `Server rate-limited your request for ${millisecondsToMinutes(
                    (createError.data.retry_after_ms as number | undefined) ?? 0
                  )} minutes!`
                : openError ?? createError?.message}
            </b>
          </Text>
        </Box>
      )}
    </Box>
  );
}
