/**
 * Contributor Leaderboard Component
 * Displays contributor rankings by points, completed issues, and payouts
 */

import React from 'react';
import type { Contributor } from '../../types/wave';

interface ContributorLeaderboardProps {
  contributors: Contributor[];
}

// Visually hidden but still reachable by screen readers — the top-3 rank
// cells render a medal emoji whose accessible name (e.g. "party popper" in
// some screen readers) does not convey the actual rank number, so the real
// number is kept in the DOM alongside it rather than only in the className.
const visuallyHiddenStyle: React.CSSProperties = {
  position: 'absolute',
  width: '1px',
  height: '1px',
  padding: 0,
  margin: '-1px',
  overflow: 'hidden',
  clip: 'rect(0, 0, 0, 0)',
  whiteSpace: 'nowrap',
  border: 0,
};

export const ContributorLeaderboard: React.FC<ContributorLeaderboardProps> = ({
  contributors,
}) => {
  return (
    <div className="contributor-leaderboard">
      <h2>Contributor Leaderboard</h2>
      <p>Top contributors by total points earned</p>

      <table className="leaderboard-table">
        <thead>
          <tr>
            <th scope="col">Rank</th>
            <th scope="col">Contributor</th>
            <th scope="col">Total Issues</th>
            <th scope="col">Completed</th>
            <th scope="col">Total Points</th>
            <th scope="col">Disbursed</th>
            <th scope="col">Pending</th>
            <th scope="col">Joined</th>
          </tr>
        </thead>
        <tbody>
          {contributors.map((contributor, index) => (
            <tr key={contributor.address} className={index < 3 ? `rank-${index + 1}` : ''}>
              <td className="rank">
                {index < 3 && <span style={visuallyHiddenStyle}>{`Rank ${index + 1}`}</span>}
                <span aria-hidden={index < 3 ? 'true' : undefined}>
                  {index === 0 && '🥇'}
                  {index === 1 && '🥈'}
                  {index === 2 && '🥉'}
                  {index > 2 && index + 1}
                </span>
              </td>
              <td className="contributor-name">
                {contributor.githubUsername ? (
                  <a
                    href={`https://github.com/${contributor.githubUsername}`}
                    target="_blank"
                    rel="noopener noreferrer"
                  >
                    @{contributor.githubUsername}
                  </a>
                ) : (
                  <span className="address">{contributor.address}</span>
                )}
              </td>
              <td>{contributor.totalIssues}</td>
              <td>{contributor.completedIssues}</td>
              <td className="points">{contributor.totalPoints}</td>
              <td className="disbursed">{contributor.totalPayout}</td>
              <td className="pending">{contributor.pendingPayout}</td>
              <td>{new Date(contributor.joinedAt).toLocaleDateString()}</td>
            </tr>
          ))}
        </tbody>
      </table>

      {contributors.length === 0 && (
        <div className="no-contributors">
          <p>No contributors yet. Be the first to claim a Wave issue!</p>
        </div>
      )}
    </div>
  );
};
