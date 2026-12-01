// mitch.pro addition: report a room (usually an unwanted invite) to site
// moderation without joining it or decrypting anything. Sends the Matrix
// report (if the homeserver supports it) and the site's own
// POST /api/matrix/report-room, then optionally leaves the room.
import React, { useCallback, useState } from 'react';
import FocusTrap from 'focus-trap-react';
import {
  Dialog,
  Overlay,
  OverlayCenter,
  OverlayBackdrop,
  Header,
  config,
  Box,
  Text,
  IconButton,
  Icon,
  Icons,
  color,
  Button,
  Spinner,
} from 'folds';
import { useMatrixClient } from '../../hooks/useMatrixClient';
import { AsyncStatus, useAsyncCallback } from '../../hooks/useAsyncCallback';
import { stopPropagation } from '../../utils/keyboard';

const DEFAULT_REASON = 'Reported chat without entering (inappropriate/scam/infohazard)';

type ReportRoomPromptProps = {
  roomId: string;
  roomName?: string;
  onDone: () => void;
  onCancel: () => void;
};
export function ReportRoomPrompt({ roomId, roomName, onDone, onCancel }: ReportRoomPromptProps) {
  const mx = useMatrixClient();
  const name = roomName || roomId;
  const [reason, setReason] = useState('');
  const [leaveToo, setLeaveToo] = useState(true);
  const [done, setDone] = useState(false);

  const [reportState, report] = useAsyncCallback<void, Error, []>(
    useCallback(async () => {
      const reasonText = reason.trim() || DEFAULT_REASON;
      try {
        await mx.reportRoom(roomId, reasonText);
      } catch (err) {
        // Conduit may not implement room reports; the site report below is
        // the one moderators act on.
        console.warn('Matrix reportRoom error:', err);
      }
      try {
        await fetch('/api/matrix/report-room', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({
            roomId,
            roomName: name,
            reason: reasonText,
            reporter: mx.getSafeUserId(),
          }),
        });
      } catch {
        // Best effort, as before.
      }
      if (leaveToo) {
        try {
          await mx.leave(roomId);
        } catch (err) {
          console.warn('Leave after report error:', err);
        }
      }
      setDone(true);
      setTimeout(onDone, 1200);
    }, [mx, roomId, name, reason, leaveToo, onDone])
  );
  const loading = reportState.status === AsyncStatus.Loading;

  return (
    <Overlay open backdrop={<OverlayBackdrop />}>
      <OverlayCenter>
        <FocusTrap
          focusTrapOptions={{
            initialFocus: false,
            onDeactivate: onCancel,
            clickOutsideDeactivates: true,
            escapeDeactivates: stopPropagation,
          }}
        >
          <Dialog variant="Surface">
            <Header
              style={{
                padding: `0 ${config.space.S200} 0 ${config.space.S400}`,
                borderBottomWidth: config.borderWidth.B300,
              }}
              variant="Surface"
              size="500"
            >
              <Box grow="Yes">
                <Text size="H4">Report Chat</Text>
              </Box>
              <IconButton size="300" onClick={onCancel} radii="300">
                <Icon src={Icons.Cross} />
              </IconButton>
            </Header>
            <Box style={{ padding: config.space.S400 }} direction="Column" gap="400">
              {done ? (
                <Text style={{ color: color.Success.Main, fontWeight: 600 }} priority="400">
                  Chat reported.
                </Text>
              ) : (
                <Box direction="Column" gap="300">
                  <Text priority="400">
                    Report <b>{name}</b> to moderators without opening it.
                  </Text>
                  <textarea
                    placeholder="Reason (harassment, scam, inappropriate content…)"
                    value={reason}
                    onChange={(evt) => setReason(evt.target.value)}
                    rows={3}
                    style={{
                      width: '100%',
                      boxSizing: 'border-box',
                      borderRadius: '8px',
                      padding: '8px 10px',
                      backgroundColor: 'rgba(128,128,128,0.15)',
                      border: '1px solid rgba(128,128,128,0.3)',
                      color: 'inherit',
                      fontSize: '13px',
                      fontFamily: 'inherit',
                      resize: 'vertical',
                      outline: 'none',
                    }}
                  />
                  <label
                    htmlFor="mitch-report-leave"
                    style={{
                      display: 'flex',
                      alignItems: 'center',
                      gap: '8px',
                      fontSize: '13px',
                      cursor: 'pointer',
                    }}
                  >
                    <input
                      id="mitch-report-leave"
                      type="checkbox"
                      checked={leaveToo}
                      onChange={(evt) => setLeaveToo(evt.target.checked)}
                      style={{ cursor: 'pointer' }}
                    />
                    <span>Leave and remove this chat from my list</span>
                  </label>
                  {reportState.status === AsyncStatus.Error && (
                    <Text style={{ color: color.Critical.Main }} size="T300">
                      Failed to report: {reportState.error.message}
                    </Text>
                  )}
                </Box>
              )}
              {!done && (
                <Box gap="200" justifyContent="End">
                  <Button variant="Secondary" fill="Soft" onClick={onCancel}>
                    <Text size="B400">Cancel</Text>
                  </Button>
                  <Button
                    type="submit"
                    variant="Critical"
                    onClick={() => report()}
                    before={
                      loading ? <Spinner fill="Solid" variant="Critical" size="200" /> : undefined
                    }
                    aria-disabled={loading}
                  >
                    <Text size="B400">{loading ? 'Submitting…' : 'Report Chat'}</Text>
                  </Button>
                </Box>
              )}
            </Box>
          </Dialog>
        </FocusTrap>
      </OverlayCenter>
    </Overlay>
  );
}
