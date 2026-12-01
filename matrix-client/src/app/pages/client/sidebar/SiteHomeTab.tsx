// mitch.pro addition: leaves the chat app for the site's home page.
import React from 'react';
import { Icon, Icons } from 'folds';
import { SidebarAvatar, SidebarItem, SidebarItemTooltip } from '../../../components/sidebar';

export function SiteHomeTab() {
  return (
    <SidebarItem>
      <SidebarItemTooltip tooltip="Back to Home">
        {(triggerRef) => (
          <SidebarAvatar
            as="button"
            ref={triggerRef}
            outlined
            onClick={() => {
              window.location.href = '/';
            }}
          >
            <Icon src={Icons.Home} />
          </SidebarAvatar>
        )}
      </SidebarItemTooltip>
    </SidebarItem>
  );
}
